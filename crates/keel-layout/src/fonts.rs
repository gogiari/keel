use parley::fontique::{
    Collection, CollectionOptions, FallbackKey, FamilyId, GenericFamily, Script, SourceCache,
};
use parley::{FontContext, FontFamilyName};
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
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

    // Prefer static multi-weight collections (`Helvetica Neue`, `Helvetica`) ahead of variable
    // fonts (`.SF NS`) so discrete `font.index` faces rasterize Regular/Medium/Bold accurately
    // in renderers that do not apply variable-font `normalized_coords` yet.
    let system_ui = resolve_family_ids(
        collection,
        &[
            "Helvetica Neue",
            "Helvetica",
            ".SF NS",
            "System Font",
            "Segoe UI",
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

    if !cjk_fallbacks.is_empty() {
        let hang = Script::from_bytes(*b"Hang");
        let hani = Script::from_bytes(*b"Hani");
        let hira = Script::from_bytes(*b"Hira");
        let kana = Script::from_bytes(*b"Kana");

        collection.set_fallbacks(FallbackKey::new(hang, None), cjk_fallbacks.iter().copied());
        collection.set_fallbacks(FallbackKey::new(hani, None), cjk_fallbacks.iter().copied());
        collection.set_fallbacks((hani, "ko"), cjk_fallbacks.iter().copied());
        collection.set_fallbacks(FallbackKey::new(hira, None), cjk_fallbacks.iter().copied());
        collection.set_fallbacks(FallbackKey::new(kana, None), cjk_fallbacks.iter().copied());
    }

    let latn = Script::from_bytes(*b"Latn");
    collection.set_fallbacks(FallbackKey::new(latn, None), sans_serif.iter().copied());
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
