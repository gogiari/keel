use base64::Engine as _;
use keel_style::{FontFaceDescriptor, FontFaceSource, FontFaceStyle};
use parley::fontique::{
    Blob, Collection, CollectionOptions, FallbackKey, FamilyId, FontInfoOverride,
    FontStyle as FontiqueFontStyle, FontWeight as FontiqueFontWeight,
    FontWidth as FontiqueFontWidth, GenericFamily, Script, SourceCache,
};
use parley::{FontContext, FontFamilyName};
use std::borrow::Cow;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use style::values::computed::font::{
    FontFamily as StyloFontFamily, GenericFontFamily as StyloGenericFontFamily, SingleFontFamily,
};

/// Curated OS core font paths for sub-5ms first-frame boot.
///
/// Only individual core system font files are memory-mapped and header-scanned
/// (no full CoreText/DirectWrite/Fontconfig enumeration on the critical path).
pub fn curated_os_font_paths() -> &'static [&'static str] {
    #[cfg(target_os = "macos")]
    {
        &[
            "/System/Library/Fonts/HelveticaNeue.ttc",
            "/System/Library/Fonts/Helvetica.ttc",
            "/System/Library/Fonts/Menlo.ttc",
            "/System/Library/Fonts/AppleSDGothicNeo.ttc",
            "/System/Library/Fonts/Times.ttc",
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/SFNSItalic.ttf",
            "/System/Library/Fonts/Apple Symbols.ttf",
            "/System/Library/Fonts/ZapfDingbats.ttf",
            "/System/Library/Fonts/Apple Color Emoji.ttc",
        ]
    }
    #[cfg(target_os = "windows")]
    {
        &[
            r"C:\Windows\Fonts\segoeui.ttf",
            r"C:\Windows\Fonts\segoeuib.ttf",
            r"C:\Windows\Fonts\arial.ttf",
            r"C:\Windows\Fonts\consola.ttf",
            r"C:\Windows\Fonts\malgun.ttf",
            r"C:\Windows\Fonts\times.ttf",
            r"C:\Windows\Fonts\seguisym.ttf",
            r"C:\Windows\Fonts\seguiemj.ttf",
        ]
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        &[
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationMono-Regular.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSerif-Regular.ttf",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansKR-Regular.ttf",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoSansSymbols-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf",
            "/usr/share/fonts/noto/NotoColorEmoji.ttf",
        ]
    }
}

/// Summary of how the fast-boot font collection was initialized.
#[derive(Clone, Debug)]
pub struct FontBootInfo {
    /// Curated font paths that existed and were loaded on boot.
    pub loaded_paths: Vec<PathBuf>,
    /// True if full system font scanning has completed (either via fallback or background load).
    pub system_fonts_loaded: bool,
}

enum SystemScanState {
    NotStarted,
    Loading(Receiver<Collection>),
    Loaded,
}

/// Manages fast-boot curated font initialization and lazy/background full system font loading.
pub struct SystemFontManager {
    state: SystemScanState,
    boot_info: FontBootInfo,
    unresolved_families: HashSet<String>,
    had_missing_glyphs: bool,
}

impl SystemFontManager {
    /// Creates a fast-boot `FontContext` using curated OS core fonts and returns its manager.
    pub fn new_fast_boot() -> (FontContext, Self) {
        let paths: Vec<&Path> = curated_os_font_paths().iter().map(Path::new).collect();
        Self::from_curated_paths(&paths)
    }

    /// Creates a `FontContext` from an explicit list of candidate font paths.
    ///
    /// If none of the candidate paths exist or yield any font family, this gracefully
    /// falls back to a full system font scan so text rendering never breaks.
    pub fn from_curated_paths(candidate_paths: &[&Path]) -> (FontContext, Self) {
        let mut collection = Collection::new(CollectionOptions {
            shared: true,
            system_fonts: false,
        });

        let loaded_paths: Vec<PathBuf> = candidate_paths
            .iter()
            .filter(|p| p.exists())
            .map(|p| p.to_path_buf())
            .collect();

        if !loaded_paths.is_empty() {
            collection.load_fonts_from_paths(&loaded_paths);
        }

        let has_any_curated = collection.family_ids().next().is_some();
        let system_fonts_loaded = if has_any_curated {
            register_curated_generics_and_fallbacks(&mut collection);
            false
        } else {
            collection.load_system_fonts();
            register_symbol_and_emoji_fallbacks(&mut collection);
            true
        };

        let font_cx = FontContext {
            collection,
            source_cache: SourceCache::new_shared(),
        };

        let manager = Self {
            state: if system_fonts_loaded {
                SystemScanState::Loaded
            } else {
                SystemScanState::NotStarted
            },
            boot_info: FontBootInfo {
                loaded_paths,
                system_fonts_loaded,
            },
            unresolved_families: HashSet::new(),
            had_missing_glyphs: false,
        };

        (font_cx, manager)
    }

    pub fn boot_info(&self) -> &FontBootInfo {
        &self.boot_info
    }

    pub fn has_system_fonts(&self) -> bool {
        matches!(self.state, SystemScanState::Loaded)
    }

    pub fn is_background_scan_running(&self) -> bool {
        matches!(self.state, SystemScanState::Loading(_))
    }

    /// Records a CSS `font-family` lookup miss and kicks off a non-blocking background
    /// full system font scan without stalling the current frame.
    pub fn note_unresolved_family(&mut self, collection: &Collection, family: &str) {
        if self.has_system_fonts() {
            return;
        }
        self.unresolved_families.insert(family.to_string());
        self.start_background_scan(collection);
    }

    /// Records that shaping encountered a `.notdef` glyph (glyph id 0) and kicks off
    /// a non-blocking background full system font scan.
    pub fn note_missing_glyph(&mut self, collection: &Collection) {
        if self.has_system_fonts() {
            return;
        }
        self.had_missing_glyphs = true;
        self.start_background_scan(collection);
    }

    /// Spawns a non-blocking background thread to load full OS system fonts into a
    /// shared clone of `collection`. No-op if already started or loaded.
    pub fn start_background_scan(&mut self, collection: &Collection) {
        if !matches!(self.state, SystemScanState::NotStarted) {
            return;
        }
        let mut bg_collection = collection.clone();
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("keel-font-scan".to_string())
            .spawn(move || {
                bg_collection.load_system_fonts();
                let _ = tx.send(bg_collection);
            });
        if spawned.is_ok() {
            self.state = SystemScanState::Loading(rx);
        }
    }

    /// Non-blocking poll for completion of a background full system font scan.
    ///
    /// Returns `true` if system fonts were merged AND either a previously-unresolved
    /// CSS family now resolves or missing glyphs were previously encountered (meaning
    /// cached text layouts should be invalidated).
    pub fn poll_background_scan(&mut self, collection: &mut Collection) -> bool {
        let merged = match &self.state {
            SystemScanState::Loading(rx) => match rx.try_recv() {
                Ok(full_collection) => Some(full_collection),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    self.state = SystemScanState::NotStarted;
                    None
                }
            },
            SystemScanState::NotStarted | SystemScanState::Loaded => None,
        };

        if let Some(full_collection) = merged {
            return self.finish_merge(collection, full_collection);
        }
        false
    }

    /// Synchronously ensures full system fonts are loaded (blocking if a background scan
    /// is already in flight, or loading directly if not started).
    ///
    /// Returns `true` if cached text layouts should be invalidated.
    pub fn ensure_system_fonts_loaded(&mut self, collection: &mut Collection) -> bool {
        let full_collection = match std::mem::replace(&mut self.state, SystemScanState::Loaded) {
            SystemScanState::Loaded => return false,
            SystemScanState::Loading(rx) => match rx.recv() {
                Ok(full) => full,
                Err(_) => {
                    let mut fallback = collection.clone();
                    fallback.load_system_fonts();
                    fallback
                }
            },
            SystemScanState::NotStarted => {
                let mut full = collection.clone();
                full.load_system_fonts();
                full
            }
        };
        self.finish_merge(collection, full_collection)
    }

    fn finish_merge(
        &mut self,
        collection: &mut Collection,
        full_collection: Collection,
    ) -> bool {
        *collection = full_collection;
        register_symbol_and_emoji_fallbacks(collection);
        self.state = SystemScanState::Loaded;
        self.boot_info.system_fonts_loaded = true;

        let any_family_resolved = self
            .unresolved_families
            .iter()
            .any(|name| collection.family_id(name).is_some());
        let needs_invalidation = any_family_resolved || self.had_missing_glyphs;
        self.unresolved_families.clear();
        self.had_missing_glyphs = false;
        needs_invalidation
    }
}

fn resolve_family_ids(collection: &mut Collection, names: &[&str]) -> Vec<FamilyId> {
    let mut ids = Vec::new();
    for &name in names {
        if let Some(id) = collection.family_id(name)
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}

fn register_curated_generics_and_fallbacks(collection: &mut Collection) {
    let first_any = collection.family_ids().next();

    // Match platform system UI fonts (`.SF NS` on macOS, `Segoe UI` on Windows) so `system-ui`
    // metrics, weights (via variable-font `normalized_coords`), and line heights match native UI.
    let system_ui = resolve_family_ids(
        collection,
        &[
            ".SF NS",
            "System Font",
            "Segoe UI",
            "Helvetica Neue",
            "Helvetica",
            "Arial",
            "DejaVu Sans",
            "Liberation Sans",
            "Apple SD Gothic Neo",
            "Malgun Gothic",
        ],
    );
    let sans_serif = resolve_family_ids(
        collection,
        &[
            "Helvetica",
            "Helvetica Neue",
            ".SF NS",
            "System Font",
            "Arial",
            "Segoe UI",
            "DejaVu Sans",
            "Liberation Sans",
            "Apple SD Gothic Neo",
            "Malgun Gothic",
        ],
    );
    let monospace = resolve_family_ids(
        collection,
        &[
            "Menlo",
            "SF Mono",
            "Consolas",
            "DejaVu Sans Mono",
            "Liberation Mono",
            "Courier New",
            "Courier",
        ],
    );
    let serif = resolve_family_ids(
        collection,
        &[
            "Times",
            "Times New Roman",
            "DejaVu Serif",
            "Liberation Serif",
            "Georgia",
        ],
    );

    let with_fallback = |mut ids: Vec<FamilyId>| -> Vec<FamilyId> {
        if ids.is_empty()
            && let Some(any) = first_any
        {
            ids.push(any);
        }
        ids
    };

    let system_ui = with_fallback(system_ui);
    let sans_serif = with_fallback(sans_serif);
    let monospace = with_fallback(monospace);
    let serif = with_fallback(serif);

    collection.set_generic_families(GenericFamily::SystemUi, system_ui.iter().copied());
    collection.set_generic_families(GenericFamily::UiSansSerif, system_ui.iter().copied());
    collection.set_generic_families(GenericFamily::SansSerif, sans_serif.iter().copied());
    collection.set_generic_families(GenericFamily::Monospace, monospace.iter().copied());
    collection.set_generic_families(GenericFamily::UiMonospace, monospace.iter().copied());
    collection.set_generic_families(GenericFamily::Serif, serif.iter().copied());
    collection.set_generic_families(GenericFamily::UiSerif, serif.iter().copied());

    // Hangul & CJK fallback chains so Korean/CJK text shapes accurately from frame 1
    // even when CSS only specifies `sans-serif`, `system-ui`, or `monospace`.
    let mut cjk_fallbacks = resolve_family_ids(
        collection,
        &[
            "Apple SD Gothic Neo",
            "Malgun Gothic",
            "Noto Sans CJK KR",
            "Noto Sans KR",
            "Noto Sans CJK SC",
            "Noto Sans CJK",
        ],
    );
    if cjk_fallbacks.is_empty() {
        cjk_fallbacks.extend(sans_serif.iter().copied());
    }

    // Symbol fallbacks resolve UI glyphs like `✕` (U+2715) and `⌄` (U+2304) to crisp vector
    // outlines without interfering with primary Latin/CJK metrics or color emoji selection.
    let symbol_fallbacks = resolve_symbol_fallback_ids(collection);
    let append_unique = |base: &[FamilyId], extra: &[FamilyId]| -> Vec<FamilyId> {
        let mut out = base.to_vec();
        for &id in extra {
            if !out.contains(&id) {
                out.push(id);
            }
        }
        out
    };

    let cjk_with_symbols = append_unique(&cjk_fallbacks, &symbol_fallbacks);
    if !cjk_with_symbols.is_empty() {
        let hang = Script::from_bytes(*b"Hang");
        let hani = Script::from_bytes(*b"Hani");
        let hira = Script::from_bytes(*b"Hira");
        let kana = Script::from_bytes(*b"Kana");

        collection.set_fallbacks(
            FallbackKey::new(hang, None),
            cjk_with_symbols.iter().copied(),
        );
        collection.set_fallbacks(
            FallbackKey::new(hani, None),
            cjk_with_symbols.iter().copied(),
        );
        collection.set_fallbacks((hani, "ko"), cjk_with_symbols.iter().copied());
        collection.set_fallbacks(
            FallbackKey::new(hira, None),
            cjk_with_symbols.iter().copied(),
        );
        collection.set_fallbacks(
            FallbackKey::new(kana, None),
            cjk_with_symbols.iter().copied(),
        );
    }

    let latn_with_symbols = append_unique(&sans_serif, &symbol_fallbacks);
    let latn = Script::from_bytes(*b"Latn");
    collection.set_fallbacks(
        FallbackKey::new(latn, None),
        latn_with_symbols.iter().copied(),
    );

    let common_fallbacks = append_unique(&latn_with_symbols, &cjk_fallbacks);
    if !common_fallbacks.is_empty() {
        let zyyy = Script::from_bytes(*b"Zyyy");
        let zinh = Script::from_bytes(*b"Zinh");
        collection.set_fallbacks(
            FallbackKey::new(zyyy, None),
            common_fallbacks.iter().copied(),
        );
        collection.set_fallbacks(
            FallbackKey::new(zinh, None),
            common_fallbacks.iter().copied(),
        );
    }

    let emoji_families = resolve_emoji_family_ids(collection);
    if !emoji_families.is_empty() {
        collection.set_generic_families(GenericFamily::Emoji, emoji_families.iter().copied());
    }
}

fn resolve_symbol_fallback_ids(collection: &mut Collection) -> Vec<FamilyId> {
    resolve_family_ids(
        collection,
        &[
            "Apple Symbols",
            "Zapf Dingbats",
            "Menlo",
            "Segoe UI Symbol",
            "Noto Sans Symbols 2",
            "Noto Sans Symbols",
            "Symbola",
            "DejaVu Sans",
        ],
    )
}

fn resolve_emoji_family_ids(collection: &mut Collection) -> Vec<FamilyId> {
    resolve_family_ids(
        collection,
        &[
            "Apple Color Emoji",
            "Segoe UI Emoji",
            "Noto Color Emoji",
        ],
    )
}

/// Ensures Common/Inherited/Latin/Han fallback chains include OS symbol fonts (`Apple Symbols`,
/// `Zapf Dingbats`, `Menlo`, etc.) and `GenericFamily::Emoji` is populated even after a full
/// system font scan.
fn register_symbol_and_emoji_fallbacks(collection: &mut Collection) {
    let symbol_ids = resolve_symbol_fallback_ids(collection);
    if !symbol_ids.is_empty() {
        for script_bytes in [*b"Zyyy", *b"Zinh", *b"Latn", *b"Hani", *b"Hang"] {
            let key = FallbackKey::new(Script::from_bytes(script_bytes), None);
            let existing: Vec<FamilyId> = collection.fallback_families(key).collect();
            let missing: Vec<FamilyId> = symbol_ids
                .iter()
                .copied()
                .filter(|id| !existing.contains(id))
                .collect();
            if !missing.is_empty() {
                collection.append_fallbacks(key, missing.into_iter());
            }
        }
    }
    let emoji_ids = resolve_emoji_family_ids(collection);
    if !emoji_ids.is_empty() && collection.generic_families(GenericFamily::Emoji).next().is_none() {
        collection.set_generic_families(GenericFamily::Emoji, emoji_ids.into_iter());
    }
}

/// Computes a stable deduplication hash for a `@font-face` descriptor.
pub(crate) fn font_face_descriptor_key(descriptor: &FontFaceDescriptor) -> u64 {
    let mut hasher = DefaultHasher::new();
    descriptor.family.to_ascii_lowercase().hash(&mut hasher);
    if let Some((min, max)) = descriptor.weight_range {
        min.to_bits().hash(&mut hasher);
        max.to_bits().hash(&mut hasher);
    }
    match descriptor.style {
        None => 0u8.hash(&mut hasher),
        Some(FontFaceStyle::Normal) => 1u8.hash(&mut hasher),
        Some(FontFaceStyle::Italic) => 2u8.hash(&mut hasher),
        Some(FontFaceStyle::Oblique(deg)) => {
            3u8.hash(&mut hasher);
            deg.to_bits().hash(&mut hasher);
        }
    }
    for src in &descriptor.sources {
        match src {
            FontFaceSource::Url {
                raw_url,
                resolved_url,
                format_hint,
            } => {
                1u8.hash(&mut hasher);
                raw_url.hash(&mut hasher);
                resolved_url.hash(&mut hasher);
                format_hint.hash(&mut hasher);
            }
            FontFaceSource::Local(name) => {
                2u8.hash(&mut hasher);
                name.hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

/// Decodes a `data:` URI (base64 or URL-percent-encoded) into raw bytes.
pub fn decode_data_uri(uri: &str) -> Option<Vec<u8>> {
    let trimmed = uri.trim();
    if trimmed.len() < 5 || !trimmed[..5].eq_ignore_ascii_case("data:") {
        return None;
    }
    let rest = &trimmed[5..];
    let (meta, payload) = rest.split_once(',')?;
    let is_base64 = meta
        .split(';')
        .any(|part| part.trim().eq_ignore_ascii_case("base64"));

    if is_base64 {
        let cleaned: String = payload
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        base64::engine::general_purpose::STANDARD
            .decode(&cleaned)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&cleaned))
            .ok()
    } else {
        Some(percent_decode_bytes(payload))
    }
}

fn percent_decode_bytes(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn strip_query_and_fragment(s: &str) -> &str {
    let s = s.split('#').next().unwrap_or(s);
    s.split('?').next().unwrap_or(s)
}

fn is_unsupported_font_source(raw_url: &str, format_hint: Option<&str>) -> bool {
    if let Some(hint) = format_hint {
        if matches!(hint, "embedded-opentype" | "eot" | "svg") {
            return true;
        }
    }
    let trimmed = raw_url.trim();
    if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("data:") {
        return false;
    }
    let clean = strip_query_and_fragment(trimmed).to_ascii_lowercase();
    clean.ends_with(".eot") || clean.ends_with(".svg")
}

/// Decodes raw font bytes (`woff2`, `woff`, `ttf`, `otf`, `ttc`) into raw OpenType/TrueType SFNT bytes.
pub fn decode_font_bytes(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.len() < 4 {
        return None;
    }
    match &raw[..4] {
        b"wOF2" => wuff::decompress_woff2(raw).ok(),
        b"wOFF" => wuff::decompress_woff1(raw).ok(),
        [0x00, 0x01, 0x00, 0x00] | b"OTTO" | b"true" | b"ttcf" => Some(raw.to_vec()),
        _ => None,
    }
}

fn resolve_local_font_path(
    raw_url: &str,
    resolved_url: Option<&str>,
    base_dir: Option<&Path>,
) -> Option<PathBuf> {
    let raw = raw_url.trim();
    if raw.len() >= 7
        && (raw[..7].eq_ignore_ascii_case("http://")
            || (raw.len() >= 8 && raw[..8].eq_ignore_ascii_case("https://")))
    {
        return None;
    }

    if raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("file://") {
        let clean = strip_query_and_fragment(raw);
        if let Ok(parsed) = url::Url::parse(clean)
            && let Ok(path) = parsed.to_file_path()
            && path.is_file()
        {
            return Some(path);
        }
        return None;
    }

    let clean_raw = strip_query_and_fragment(raw);
    let decoded_raw = String::from_utf8_lossy(&percent_decode_bytes(clean_raw)).into_owned();

    if decoded_raw.starts_with('/') {
        let direct = PathBuf::from(&decoded_raw);
        if direct.is_file() {
            return Some(direct);
        }
        // Root-relative web bundle path (e.g. `/assets/font.woff2` when `--css` is `dist/assets/index.css`
        // or `dist/index.css`): resolve against `base_dir` and its immediate ancestor bundle roots.
        let rel = decoded_raw.trim_start_matches('/');
        if let Some(base) = base_dir {
            let mut cur = Some(base);
            for _ in 0..5 {
                let Some(dir) = cur else {
                    break;
                };
                let candidate = dir.join(rel);
                if candidate.is_file() {
                    return Some(candidate);
                }
                cur = dir.parent();
            }
        }
        return None;
    }

    if let Some(base) = base_dir {
        let candidate = base.join(&decoded_raw);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Some(res) = resolved_url {
        let res = res.trim();
        if res.len() >= 7 && res[..7].eq_ignore_ascii_case("file://") {
            let clean = strip_query_and_fragment(res);
            if let Ok(parsed) = url::Url::parse(clean)
                && let Ok(path) = parsed.to_file_path()
                && path.is_file()
            {
                return Some(path);
            }
        }
    }

    None
}

/// Resolves and decodes the first supported source (`woff2`, `woff`, `ttf`, `otf`) of a
/// `@font-face` descriptor into raw SFNT bytes.
pub fn load_font_face_bytes(
    descriptor: &FontFaceDescriptor,
    base_dir: Option<&Path>,
) -> Option<Vec<u8>> {
    for source in &descriptor.sources {
        let FontFaceSource::Url {
            raw_url,
            resolved_url,
            format_hint,
        } = source
        else {
            continue;
        };
        if is_unsupported_font_source(raw_url, format_hint.as_deref()) {
            continue;
        }
        let raw_bytes = if raw_url.trim().len() >= 5
            && raw_url.trim()[..5].eq_ignore_ascii_case("data:")
        {
            decode_data_uri(raw_url)
        } else if let Some(res) = resolved_url
            && res.trim().len() >= 5
            && res.trim()[..5].eq_ignore_ascii_case("data:")
        {
            decode_data_uri(res)
        } else {
            let path = resolve_local_font_path(raw_url, resolved_url.as_deref(), base_dir)?;
            std::fs::read(path).ok()
        };
        let Some(raw_bytes) = raw_bytes else {
            continue;
        };
        if let Some(sfnt) = decode_font_bytes(&raw_bytes) {
            return Some(sfnt);
        }
    }
    None
}

/// Decodes a CSS `@font-face` descriptor and registers the resulting font into a `fontique::Collection`
/// using the CSS-declared family name, weight, style, and width overrides.
pub fn register_font_face(
    collection: &mut Collection,
    descriptor: &FontFaceDescriptor,
    base_dir: Option<&Path>,
) -> bool {
    let Some(sfnt_bytes) = load_font_face_bytes(descriptor, base_dir) else {
        return false;
    };
    let family_name = descriptor.family.trim();
    if family_name.is_empty() {
        return false;
    }

    let weight = descriptor.weight_range.and_then(|(min, max)| {
        if (max - min).abs() < 0.5 {
            Some(FontiqueFontWeight::new(min))
        } else {
            None
        }
    });
    let style = descriptor.style.map(|s| match s {
        FontFaceStyle::Normal => FontiqueFontStyle::Normal,
        FontFaceStyle::Italic => FontiqueFontStyle::Italic,
        FontFaceStyle::Oblique(deg) => FontiqueFontStyle::Oblique(Some(deg)),
    });
    let width = descriptor.width_range.and_then(|(min, max)| {
        if (max - min).abs() < 0.5 {
            Some(FontiqueFontWidth::from_percentage(min))
        } else {
            None
        }
    });

    let info_override = FontInfoOverride {
        family_name: Some(family_name),
        width,
        style,
        weight,
        axes: None,
    };
    let blob = Blob::new(Arc::new(sfnt_bytes));
    !collection.register_fonts(blob, Some(info_override)).is_empty()
}

/// Translates Stylo's computed CSS `font-family` list into Parley's `FontFamilyName` list.
///
/// Recognizes browser/Tailwind system aliases (`-apple-system`, `BlinkMacSystemFont`,
/// `ui-sans-serif`, `ui-serif`, `ui-monospace`, `ui-rounded`) as generic families so they
/// resolve directly to the curated OS core fonts without triggering a system font scan.
pub fn font_families_from_computed(
    computed: &StyloFontFamily,
) -> Vec<FontFamilyName<'static>> {
    let mut out = Vec::with_capacity(computed.families.list.len().max(1));
    for single in computed.families.iter() {
        let mapped = match single {
            SingleFontFamily::Generic(g) => {
                let parley_generic = match g {
                    StyloGenericFontFamily::Serif => GenericFamily::Serif,
                    StyloGenericFontFamily::SansSerif | StyloGenericFontFamily::None => {
                        GenericFamily::SansSerif
                    }
                    StyloGenericFontFamily::Monospace => GenericFamily::Monospace,
                    StyloGenericFontFamily::Cursive => GenericFamily::Cursive,
                    StyloGenericFontFamily::Fantasy => GenericFamily::Fantasy,
                    StyloGenericFontFamily::SystemUi => GenericFamily::SystemUi,
                };
                FontFamilyName::Generic(parley_generic)
            }
            SingleFontFamily::FamilyName(fam) => {
                let raw: &str = fam.name.as_ref();
                if raw.eq_ignore_ascii_case("-apple-system")
                    || raw.eq_ignore_ascii_case("blinkmacsystemfont")
                    || raw.eq_ignore_ascii_case("system-ui")
                {
                    FontFamilyName::Generic(GenericFamily::SystemUi)
                } else if raw.eq_ignore_ascii_case("ui-sans-serif") {
                    FontFamilyName::Generic(GenericFamily::UiSansSerif)
                } else if raw.eq_ignore_ascii_case("ui-serif") {
                    FontFamilyName::Generic(GenericFamily::UiSerif)
                } else if raw.eq_ignore_ascii_case("ui-monospace") {
                    FontFamilyName::Generic(GenericFamily::UiMonospace)
                } else if raw.eq_ignore_ascii_case("ui-rounded") {
                    FontFamilyName::Generic(GenericFamily::UiRounded)
                } else if raw.eq_ignore_ascii_case("emoji") {
                    FontFamilyName::Generic(GenericFamily::Emoji)
                } else if raw.eq_ignore_ascii_case("math") {
                    FontFamilyName::Generic(GenericFamily::Math)
                } else if raw.eq_ignore_ascii_case("fangsong") {
                    FontFamilyName::Generic(GenericFamily::FangSong)
                } else {
                    FontFamilyName::Named(Cow::Owned(raw.to_string()))
                }
            }
        };
        if !out.contains(&mapped) {
            out.push(mapped);
        }
    }
    if out.is_empty() {
        out.push(FontFamilyName::Generic(GenericFamily::SansSerif));
    }
    out
}

/// Returns `true` when `family` is a proprietary system font exclusive to another OS
/// (e.g. `"Apple SD Gothic Neo"` on Linux/Windows, or `"Malgun Gothic"` / `"Segoe UI"`
/// on macOS/Linux) that will not be found by scanning the host OS's full font library.
///
/// Skipping these during lazy-scan detection preserves standard CSS fallback order
/// during shaping while preventing cross-OS system font stacks like
/// `"Apple SD Gothic Neo", "Malgun Gothic", sans-serif` from triggering a wasteful
/// full OS font scan on non-matching platforms.
pub(crate) fn is_foreign_os_system_font(family: &str) -> bool {
    #[cfg(not(target_os = "macos"))]
    if family.eq_ignore_ascii_case("apple sd gothic neo")
        || family.eq_ignore_ascii_case("menlo")
        || family.eq_ignore_ascii_case(".sf ns")
        || family.eq_ignore_ascii_case("sf pro")
        || family.eq_ignore_ascii_case("sf pro text")
        || family.eq_ignore_ascii_case("sf pro display")
        || family.eq_ignore_ascii_case("sf mono")
    {
        return true;
    }

    #[cfg(not(target_os = "windows"))]
    if family.eq_ignore_ascii_case("malgun gothic")
        || family.eq_ignore_ascii_case("segoe ui")
        || family.eq_ignore_ascii_case("consolas")
    {
        return true;
    }

    false
}
