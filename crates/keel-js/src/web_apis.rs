//! Core Web Platform Rust host bindings (`globalThis.__keelWeb`):
//! - WHATWG `URL` parser backed by Servo's `url = "2"` crate
//! - OS cryptographic randomness (`crypto.getRandomValues`, `crypto.randomUUID`) via `getrandom`
//! - Real Stylo CSS `@supports` / `CSS.supports()` evaluation
//! - Off-thread async `fetch()` (`http://` HTTP/1.1 + `file://`) via `NativeWorkerPool`

use crate::HostSlot;
use crate::native_escape::{NativeJobTask, NativeJobValue};
use flate2::read::{GzDecoder, ZlibDecoder};
use std::borrow::Cow;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::OnceLock;
use std::time::Duration;
use style::context::QuirksMode;
use style::parser::ParserContext;
use style::stylesheets::supports_rule::{Declaration, parse_condition_or_declaration};
use style::stylesheets::{CssRuleType, Namespaces, Origin, UrlExtraData};
use style::substitution::AttrTaint;
use style_traits::ParsingMode;
use url::Url;
use v8::{ExternalReference, MapFnTo};

// ============================================================================
// Snapshot-safe ExternalReference & Binding Installation
// ============================================================================

pub(crate) fn push_web_api_external_references(v: &mut Vec<ExternalReference>) {
    v.push(ExternalReference {
        function: cb_url_parse.map_fn_to(),
    });
    v.push(ExternalReference {
        function: cb_url_can_parse.map_fn_to(),
    });
    v.push(ExternalReference {
        function: cb_crypto_get_random_values.map_fn_to(),
    });
    v.push(ExternalReference {
        function: cb_crypto_random_uuid.map_fn_to(),
    });
    v.push(ExternalReference {
        function: cb_css_supports.map_fn_to(),
    });
    v.push(ExternalReference {
        function: cb_fetch_async.map_fn_to(),
    });
}

fn set_web_fn(
    scope: &mut v8::PinScope<'_, '_>,
    obj: v8::Local<v8::Object>,
    name: &str,
    cb: impl v8::MapFnTo<v8::FunctionCallback>,
) {
    let key = v8::String::new(scope, name).unwrap();
    let tmpl = v8::FunctionTemplate::builder(cb).build(scope);
    let func = tmpl.get_function(scope).unwrap();
    obj.set(scope, key.into(), func.into());
}

/// Installs all snapshot-safe `__keelWeb` bindings onto `globalThis.__keelWeb`.
pub(crate) fn install_web_api_bindings(scope: &mut v8::PinScope<'_, '_>) {
    let web = v8::Object::new(scope);

    set_web_fn(scope, web, "parseUrl", cb_url_parse);
    set_web_fn(scope, web, "canParseUrl", cb_url_can_parse);
    set_web_fn(scope, web, "getRandomValues", cb_crypto_get_random_values);
    set_web_fn(scope, web, "randomUUID", cb_crypto_random_uuid);
    set_web_fn(scope, web, "cssSupports", cb_css_supports);
    set_web_fn(scope, web, "fetch", cb_fetch_async);

    crate::html_parser::install_html_parser_bindings(scope, web);

    let global = scope.get_current_context().global(scope);
    let key = v8::String::new(scope, "__keelWeb").unwrap();
    global.set(scope, key.into(), web.into());
}

// ============================================================================
// WHATWG URL Parsing (`url = "2"`)
// ============================================================================

fn parse_whatwg_url(input: &str, base: Option<&str>) -> Option<Url> {
    match base {
        Some(base_str) => {
            let base_url = Url::parse(base_str).ok()?;
            base_url.join(input).ok()
        }
        None => Url::parse(input).ok(),
    }
}

pub(crate) fn cb_url_parse(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let input = args.get(0).to_rust_string_lossy(scope);
    let base_arg = args.get(1);
    let base = if base_arg.is_undefined() || base_arg.is_null() {
        None
    } else {
        Some(base_arg.to_rust_string_lossy(scope))
    };

    let Some(parsed) = parse_whatwg_url(&input, base.as_deref()) else {
        rv.set_null();
        return;
    };

    let href = parsed.as_str();
    let origin = parsed.origin().ascii_serialization();
    let protocol = format!("{}:", parsed.scheme());
    let username = parsed.username();
    let password = parsed.password().unwrap_or("");
    let hostname = parsed.host_str().unwrap_or("");
    let port = parsed.port().map(|p| p.to_string()).unwrap_or_default();
    let host = if !hostname.is_empty() && !port.is_empty() {
        format!("{hostname}:{port}")
    } else {
        hostname.to_string()
    };
    let pathname = parsed.path();
    let search = match parsed.query() {
        Some(q) if !q.is_empty() => format!("?{q}"),
        _ => String::new(),
    };
    let hash = match parsed.fragment() {
        Some(f) if !f.is_empty() => format!("#{f}"),
        _ => String::new(),
    };

    let parts: [&str; 11] = [
        href,
        &origin,
        &protocol,
        username,
        password,
        &host,
        hostname,
        &port,
        pathname,
        &search,
        &hash,
    ];
    let arr = v8::Array::new(scope, parts.len() as i32);
    for (i, s) in parts.iter().enumerate() {
        let v = v8::String::new(scope, s).unwrap();
        arr.set_index(scope, i as u32, v.into());
    }
    rv.set(arr.into());
}

pub(crate) fn cb_url_can_parse(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let input = args.get(0).to_rust_string_lossy(scope);
    let base_arg = args.get(1);
    let base = if base_arg.is_undefined() || base_arg.is_null() {
        None
    } else {
        Some(base_arg.to_rust_string_lossy(scope))
    };
    rv.set_bool(parse_whatwg_url(&input, base.as_deref()).is_some());
}

// ============================================================================
// OS Cryptographic Randomness (`crypto.getRandomValues` / `crypto.randomUUID`)
// ============================================================================

pub(crate) fn cb_crypto_get_random_values(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let val = args.get(0);
    let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(val) else {
        let msg = v8::String::new(scope, "getRandomValues expects an integer TypedArray").unwrap();
        let err = v8::Exception::type_error(scope, msg);
        scope.throw_exception(err);
        return;
    };
    let byte_len = view.byte_length();
    if byte_len > 65536 {
        let msg = v8::String::new(
            scope,
            "The ArrayBufferView's byte length exceeds the maximum allowed (65536 bytes)",
        )
        .unwrap();
        let err = v8::Exception::range_error(scope, msg);
        scope.throw_exception(err);
        return;
    }
    if byte_len > 0 {
        let byte_off = view.byte_offset();
        let k_buffer = v8::String::new(scope, "buffer").unwrap();
        let store = if let Some(inner) = view.get(scope, k_buffer.into()) {
            if let Ok(ab) = v8::Local::<v8::ArrayBuffer>::try_from(inner) {
                if ab.was_detached() {
                    let msg = v8::String::new(scope, "ArrayBuffer has been detached").unwrap();
                    let err = v8::Exception::type_error(scope, msg);
                    scope.throw_exception(err);
                    return;
                }
                ab.get_backing_store()
            } else if let Ok(sab) = v8::Local::<v8::SharedArrayBuffer>::try_from(inner) {
                sab.get_backing_store()
            } else {
                let Some(s) = view.get_backing_store() else {
                    let msg = v8::String::new(scope, "TypedArray has no backing store").unwrap();
                    let err = v8::Exception::type_error(scope, msg);
                    scope.throw_exception(err);
                    return;
                };
                s
            }
        } else {
            let Some(s) = view.get_backing_store() else {
                let msg = v8::String::new(scope, "TypedArray has no backing store").unwrap();
                let err = v8::Exception::type_error(scope, msg);
                scope.throw_exception(err);
                return;
            };
            s
        };

        if byte_off
            .checked_add(byte_len)
            .is_none_or(|end| end > store.byte_length())
        {
            let msg = v8::String::new(scope, "TypedArray backing store out of bounds").unwrap();
            let err = v8::Exception::range_error(scope, msg);
            scope.throw_exception(err);
            return;
        }
        if let Some(data_ptr) = store.data() {
            // SAFETY: Bounds verified above (`byte_off + byte_len <= store.byte_length()`),
            // and V8 executes synchronously on this thread with exclusive access to `view`.
            let slice = unsafe {
                std::slice::from_raw_parts_mut((data_ptr.as_ptr() as *mut u8).add(byte_off), byte_len)
            };
            if let Err(e) = getrandom::fill(slice) {
                let msg = v8::String::new(scope, &format!("OS CSPRNG error: {e}")).unwrap();
                let err = v8::Exception::error(scope, msg);
                scope.throw_exception(err);
                return;
            }
        }
    }
    rv.set(val);
}

pub(crate) fn cb_crypto_random_uuid(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let mut bytes = [0u8; 16];
    if let Err(e) = getrandom::fill(&mut bytes) {
        let msg = v8::String::new(scope, &format!("OS CSPRNG error: {e}")).unwrap();
        let err = v8::Exception::error(scope, msg);
        scope.throw_exception(err);
        return;
    }
    // RFC 4122 version 4 UUID
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let uuid = format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    );
    let s = v8::String::new(scope, &uuid).unwrap();
    rv.set(s.into());
}

// ============================================================================
// Stylo-backed CSS.supports()
// ============================================================================

static DEFAULT_CSS_URL_EXTRA: OnceLock<UrlExtraData> = OnceLock::new();

fn default_css_url_extra() -> &'static UrlExtraData {
    DEFAULT_CSS_URL_EXTRA
        .get_or_init(|| UrlExtraData::from(Url::parse("http://localhost/").unwrap()))
}

pub(crate) fn eval_css_supports(arg1: &str, arg2: Option<&str>) -> bool {
    let namespaces = Namespaces::default();
    let mut cx = ParserContext::new(
        Origin::Author,
        default_css_url_extra(),
        Some(CssRuleType::Style),
        ParsingMode::DEFAULT,
        QuirksMode::NoQuirks,
        Cow::Borrowed(&namespaces),
        None,
        None,
        AttrTaint::default(),
    );

    if let Some(value) = arg2 {
        let prop = arg1.trim();
        let val = value.trim();
        if prop.is_empty() || val.is_empty() {
            return false;
        }
        // Validate property name is a single CSS identifier.
        let mut prop_parser = cssparser::Parser::new(prop);
        let valid_ident = prop_parser
            .parse_entirely(|p| -> Result<(), cssparser::ParseError<()>> {
                p.expect_ident()?;
                Ok(())
            })
            .is_ok();
        if !valid_ident {
            return false;
        }
        let decl = Declaration(format!("{prop}: {val}"));
        decl.eval(&mut cx)
    } else {
        let cond = arg1.trim();
        if cond.is_empty() {
            return false;
        }
        let mut parser = cssparser::Parser::new(cond);
        match parser.parse_entirely(parse_condition_or_declaration) {
            Ok(parsed) => parsed.eval(&mut cx),
            Err(_) => false,
        }
    }
}

pub(crate) fn cb_css_supports(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    if args.length() == 0 {
        rv.set_bool(false);
        return;
    }
    let arg1 = args.get(0).to_rust_string_lossy(scope);
    let arg2 = if args.length() >= 2 && !args.get(1).is_undefined() {
        Some(args.get(1).to_rust_string_lossy(scope))
    } else {
        None
    };
    rv.set_bool(eval_css_supports(&arg1, arg2.as_deref()));
}

// ============================================================================
// Off-Thread Async fetch() (`http://` HTTP/1.1 + `file://`)
// ============================================================================

pub(crate) struct FetchJobRequest {
    pub(crate) url: String,
    pub(crate) method: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct FetchJobResponse {
    pub(crate) status: u16,
    pub(crate) status_text: String,
    pub(crate) url: String,
    pub(crate) redirected: bool,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Box<[u8]>,
}

pub(crate) fn cb_fetch_async(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let url = args.get(0).to_rust_string_lossy(scope);
    let method = if args.get(1).is_string() {
        args.get(1).to_rust_string_lossy(scope).to_ascii_uppercase()
    } else {
        "GET".to_string()
    };

    let mut headers = Vec::new();
    if let Ok(hdr_arr) = v8::Local::<v8::Array>::try_from(args.get(2)) {
        let len = hdr_arr.length();
        for i in 0..len {
            if let Some(pair_val) = hdr_arr.get_index(scope, i)
                && let Ok(pair) = v8::Local::<v8::Array>::try_from(pair_val)
                && pair.length() >= 2
            {
                let k = pair
                    .get_index(scope, 0)
                    .map(|v| v.to_rust_string_lossy(scope))
                    .unwrap_or_default();
                let v = pair
                    .get_index(scope, 1)
                    .map(|v| v.to_rust_string_lossy(scope))
                    .unwrap_or_default();
                if !k.is_empty() {
                    headers.push((k, v));
                }
            }
        }
    }

    let body_arg = args.get(3);
    let body = if body_arg.is_null_or_undefined() {
        Vec::new()
    } else if body_arg.is_string() {
        body_arg.to_rust_string_lossy(scope).into_bytes()
    } else if let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(body_arg) {
        let len = view.byte_length();
        let mut buf = vec![0u8; len];
        if len > 0 {
            view.copy_contents(&mut buf);
        }
        buf
    } else if let Ok(ab) = v8::Local::<v8::ArrayBuffer>::try_from(body_arg) {
        let store = ab.get_backing_store();
        let len = store.byte_length();
        if len > 0
            && let Some(ptr) = store.data()
        {
            // SAFETY: Synchronous read of ArrayBuffer backing store within V8 scope.
            unsafe { std::slice::from_raw_parts(ptr.as_ptr() as *const u8, len) }.to_vec()
        } else {
            Vec::new()
        }
    } else {
        body_arg.to_rust_string_lossy(scope).into_bytes()
    };

    let req = FetchJobRequest {
        url,
        method,
        headers,
        body,
    };

    let job_id = scope
        .get_slot::<HostSlot>()
        .unwrap()
        .native_pool
        .submit(NativeJobTask::Fetch(req), false);
    rv.set_uint32(job_id);
}

fn guess_mime_from_path(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("txt" | "md") => "text/plain; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

pub(crate) fn execute_fetch_job(req: FetchJobRequest) -> (Result<NativeJobValue, String>, u64) {
    match run_fetch(req) {
        Ok(resp) => {
            let len = resp.body.len() as u64;
            (Ok(NativeJobValue::FetchResponse(resp)), len)
        }
        Err(e) => (Err(e), 0),
    }
}

fn run_fetch(mut req: FetchJobRequest) -> Result<FetchJobResponse, String> {
    let parsed = Url::parse(&req.url).map_err(|e| format!("Invalid URL '{}': {e}", req.url))?;
    match parsed.scheme() {
        "file" => {
            let path = parsed
                .to_file_path()
                .map_err(|_| format!("Invalid file:// URL '{}'", req.url))?;
            let bytes = std::fs::read(&path)
                .map_err(|e| format!("Failed to read file '{}': {e}", path.display()))?;
            let mime = guess_mime_from_path(&path).to_string();
            Ok(FetchJobResponse {
                status: 200,
                status_text: "OK".to_string(),
                url: parsed.to_string(),
                redirected: false,
                headers: vec![
                    ("content-type".to_string(), mime),
                    ("content-length".to_string(), bytes.len().to_string()),
                ],
                body: bytes.into_boxed_slice(),
            })
        }
        "http" => {
            let mut current_url = parsed;
            let mut redirected = false;
            for _hop in 0..=5 {
                let resp = execute_http1_request(&current_url, &req.method, &req.headers, &req.body)?;
                if matches!(resp.status, 301 | 302 | 303 | 307 | 308)
                    && let Some((_, loc)) = resp
                        .headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("location"))
                    && let Ok(next_url) = current_url.join(loc.trim())
                    && next_url.scheme() == "http"
                {
                    if resp.status == 303
                        || ((resp.status == 301 || resp.status == 302) && req.method == "POST")
                    {
                        req.method = "GET".to_string();
                        req.body.clear();
                    }
                    current_url = next_url;
                    redirected = true;
                    continue;
                }
                return Ok(FetchJobResponse {
                    redirected,
                    url: current_url.to_string(),
                    ..resp
                });
            }
            Err("Too many HTTP redirects".to_string())
        }
        "https" => Err(format!(
            "HTTPS fetch is not enabled in this offline build (URL: '{}')",
            req.url
        )),
        other => Err(format!("Unsupported fetch URL scheme '{other}:'")),
    }
}

fn execute_http1_request(
    url: &Url,
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
) -> Result<FetchJobResponse, String> {
    let host = url
        .host_str()
        .ok_or_else(|| format!("URL '{}' has no host", url.as_str()))?;
    let port = url.port_or_known_default().unwrap_or(80);
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("DNS resolution failed for '{host}:{port}': {e}"))?
        .next()
        .ok_or_else(|| format!("No socket address resolved for '{host}:{port}'"))?;

    let timeout = Duration::from_secs(15);
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("TCP connect failed to '{host}:{port}': {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut path_and_query = url.path().to_string();
    if path_and_query.is_empty() {
        path_and_query.push('/');
    }
    if let Some(q) = url.query() {
        path_and_query.push('?');
        path_and_query.push_str(q);
    }

    let mut req_buf = Vec::with_capacity(256 + body.len());
    let _ = write!(req_buf, "{method} {path_and_query} HTTP/1.1\r\n");

    let has_header = |name: &str| headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name));
    if !has_header("host") {
        if url.port().is_some() {
            let _ = write!(req_buf, "Host: {host}:{port}\r\n");
        } else {
            let _ = write!(req_buf, "Host: {host}\r\n");
        }
    }
    if !has_header("user-agent") {
        let _ = write!(req_buf, "User-Agent: Keel/0.1\r\n");
    }
    if !has_header("accept") {
        let _ = write!(req_buf, "Accept: */*\r\n");
    }
    if !has_header("connection") {
        let _ = write!(req_buf, "Connection: close\r\n");
    }
    if !body.is_empty() && !has_header("content-length") {
        let _ = write!(req_buf, "Content-Length: {}\r\n", body.len());
    }
    for (k, v) in headers {
        // Strip CR/LF to prevent header injection.
        let clean_k = k.replace(['\r', '\n'], "");
        let clean_v = v.replace(['\r', '\n'], "");
        let _ = write!(req_buf, "{clean_k}: {clean_v}\r\n");
    }
    req_buf.extend_from_slice(b"\r\n");
    req_buf.extend_from_slice(body);

    stream
        .write_all(&req_buf)
        .map_err(|e| format!("HTTP write failed: {e}"))?;
    let _ = stream.flush();

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader
        .read_line(&mut status_line)
        .map_err(|e| format!("HTTP status line read failed: {e}"))?;
    let status_trimmed = status_line.trim_end_matches(['\r', '\n']);
    let mut parts = status_trimmed.splitn(3, ' ');
    let _http_ver = parts
        .next()
        .filter(|v| v.starts_with("HTTP/"))
        .ok_or_else(|| format!("Malformed HTTP status line: '{status_trimmed}'"))?;
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("Invalid HTTP status code in: '{status_trimmed}'"))?;
    let status_text = parts.next().unwrap_or("").to_string();

    let mut resp_headers: Vec<(String, String)> = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    let mut content_encoding: Option<String> = None;

    loop {
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("HTTP header read failed: {e}"))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length"
                && let Ok(len) = val.parse::<usize>()
            {
                content_length = Some(len);
            } else if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            } else if key == "content-encoding" {
                content_encoding = Some(val.to_ascii_lowercase());
            }
            resp_headers.push((key, val));
        }
    }

    let raw_body = if method == "HEAD" || matches!(status, 100..=199 | 204 | 304) {
        Vec::new()
    } else if is_chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .map_err(|e| format!("HTTP body read failed: {e}"))?;
        buf
    } else {
        let mut buf = Vec::new();
        reader
            .read_to_end(&mut buf)
            .map_err(|e| format!("HTTP body read failed: {e}"))?;
        buf
    };

    let decoded_body = match content_encoding.as_deref() {
        Some("gzip") => {
            let mut dec = GzDecoder::new(&raw_body[..]);
            let mut out = Vec::new();
            dec.read_to_end(&mut out)
                .map_err(|e| format!("HTTP gzip decode failed: {e}"))?;
            out
        }
        Some("deflate") => {
            let mut dec = ZlibDecoder::new(&raw_body[..]);
            let mut out = Vec::new();
            dec.read_to_end(&mut out)
                .map_err(|e| format!("HTTP deflate decode failed: {e}"))?;
            out
        }
        _ => raw_body,
    };

    Ok(FetchJobResponse {
        status,
        status_text,
        url: url.to_string(),
        redirected: false,
        headers: resp_headers,
        body: decoded_body.into_boxed_slice(),
    })
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader
            .read_line(&mut size_line)
            .map_err(|e| format!("Chunked size read failed: {e}"))?;
        if n == 0 {
            break;
        }
        let hex_part = size_line
            .trim()
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let chunk_size = usize::from_str_radix(hex_part, 16)
            .map_err(|e| format!("Invalid chunked size '{hex_part}': {e}"))?;
        if chunk_size == 0 {
            // Drain trailer lines until empty line.
            loop {
                let mut trailer = String::new();
                let tn = reader
                    .read_line(&mut trailer)
                    .map_err(|e| format!("Chunked trailer read failed: {e}"))?;
                if tn == 0 || trailer.trim().is_empty() {
                    break;
                }
            }
            break;
        }
        let start = out.len();
        out.resize(start + chunk_size, 0);
        reader
            .read_exact(&mut out[start..])
            .map_err(|e| format!("Chunked payload read failed: {e}"))?;
        let mut crlf = [0u8; 2];
        let _ = reader.read_exact(&mut crlf);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use crate::{
        JsRuntime, KeyEventInit, SNAPSHOT_HEADER_LEN, SNAPSHOT_HEADER_MAGIC, V8Runtime,
        create_base_snapshot, extend_snapshot, snapshot_abi_hash,
    };
    use keel_dom::Dom;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    fn run_core_web_apis_suite(rt: &mut V8Runtime, dom: &mut Dom) {
        let out = rt
            .eval_string(
                dom,
                r#"
                // 1. URL & URLSearchParams
                const u = new URL('/api/items?b=2&a=1&a=3#sec', 'http://localhost:3000/base/');
                if (u.href !== 'http://localhost:3000/api/items?b=2&a=1&a=3#sec') throw new Error('url href: ' + u.href);
                if (u.origin !== 'http://localhost:3000') throw new Error('url origin: ' + u.origin);
                if (u.protocol !== 'http:' || u.host !== 'localhost:3000' || u.hostname !== 'localhost' || u.port !== '3000') throw new Error('url host');
                if (u.pathname !== '/api/items' || u.search !== '?b=2&a=1&a=3' || u.hash !== '#sec') throw new Error('url parts');
                if (u.searchParams.get('a') !== '1') throw new Error('sp get');
                if (u.searchParams.getAll('a').join(',') !== '1,3') throw new Error('sp getAll');
                if (u.searchParams.size !== 3) throw new Error('sp size');
                u.searchParams.set('c', 'hello world');
                u.searchParams.delete('b');
                u.searchParams.sort();
                if (!u.search.includes('c=hello+world') || u.search.includes('b=')) throw new Error('sp live sync: ' + u.search);
                if (!URL.canParse('https://example.com/a') || URL.canParse('not a url')) throw new Error('URL.canParse');
                let invalidUrlThrew = false;
                try { new URL('not a valid url'); } catch (e) { invalidUrlThrew = e instanceof TypeError; }
                if (!invalidUrlThrew) throw new Error('invalid URL did not throw TypeError');

                // 2. TextEncoder & TextDecoder (including streaming & fatal)
                const enc = new TextEncoder();
                const dec = new TextDecoder();
                const sample = 'Hello 안녕 🚀';
                const encoded = enc.encode(sample);
                if (dec.decode(encoded) !== sample) throw new Error('utf8 roundtrip');
                const streamDec = new TextDecoder('utf-8');
                const splitAt = encoded.length - 2; // split 4-byte emoji
                const part1 = streamDec.decode(encoded.subarray(0, splitAt), { stream: true });
                const part2 = streamDec.decode(encoded.subarray(splitAt));
                if (part1 + part2 !== sample) throw new Error('stream decode failed: ' + part1 + part2);
                const bomBytes = new Uint8Array([0xEF, 0xBB, 0xBF, 0x41]);
                if (new TextDecoder().decode(bomBytes) !== 'A') throw new Error('BOM strip failed');
                if (new TextDecoder('utf-8', { ignoreBOM: true }).decode(bomBytes).charCodeAt(0) !== 0xFEFF) throw new Error('ignoreBOM failed');
                let fatalThrew = false;
                try { new TextDecoder('utf-8', { fatal: true }).decode(new Uint8Array([0xFF, 0xFE])); } catch (e) { fatalThrew = e instanceof TypeError; }
                if (!fatalThrew) throw new Error('fatal utf8 did not throw');

                // 3. atob / btoa
                const b64 = btoa('Keel Native!');
                if (b64 !== 'S2VlbCBOYXRpdmUh') throw new Error('btoa: ' + b64);
                if (atob(' S2VlbCBO\nYXRpdmUh ') !== 'Keel Native!') throw new Error('atob');

                // 4. crypto.randomUUID & crypto.getRandomValues
                const uuid1 = crypto.randomUUID();
                const uuid2 = crypto.randomUUID();
                const uuidRe = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
                if (!uuidRe.test(uuid1) || !uuidRe.test(uuid2) || uuid1 === uuid2) throw new Error('uuid invalid: ' + uuid1);
                const rnd = new Uint8Array(32);
                const retRnd = crypto.getRandomValues(rnd);
                if (retRnd !== rnd || rnd.every((b) => b === 0)) throw new Error('getRandomValues failed');

                // 5. structuredClone (including circular refs, Map, Set, Date, RegExp, TypedArray, Error)
                const orig = {
                  n: 42,
                  d: new Date(1700000000000),
                  re: /keel[0-9]+/gi,
                  m: new Map([['k', { nested: true }]]),
                  s: new Set([1, 2, 3]),
                  u8: new Uint8Array([10, 20, 30]),
                  err: new TypeError('boom'),
                };
                orig.self = orig;
                const cloned = structuredClone(orig);
                if (cloned === orig || cloned.self !== cloned) throw new Error('circular clone failed');
                if (cloned.d.getTime() !== 1700000000000 || cloned.re.flags !== 'gi') throw new Error('Date/RegExp clone');
                if (cloned.m.get('k').nested !== true || cloned.m.get('k') === orig.m.get('k')) throw new Error('Map clone');
                if (!cloned.s.has(3) || cloned.u8[1] !== 20 || cloned.u8.buffer === orig.u8.buffer) throw new Error('Set/TA clone');
                if (!(cloned.err instanceof TypeError) || cloned.err.message !== 'boom') throw new Error('Error clone');

                // 6. localStorage & sessionStorage (Proxy bracket + Storage API)
                localStorage.clear();
                sessionStorage.clear();
                localStorage.setItem('theme', 'dark');
                localStorage.count = '7';
                sessionStorage.setItem('token', 'abc');
                if (localStorage.getItem('theme') !== 'dark' || localStorage.theme !== 'dark') throw new Error('ls get');
                if (localStorage.getItem('count') !== '7' || localStorage.length !== 2) throw new Error('ls proxy set');
                if (Object.keys(localStorage).sort().join(',') !== 'count,theme') throw new Error('ls Object.keys: ' + Object.keys(localStorage).join(','));
                if (sessionStorage.getItem('theme') !== null || sessionStorage.token !== 'abc') throw new Error('ss isolation');
                delete localStorage.count;
                if (localStorage.length !== 1 || localStorage.key(0) !== 'theme') throw new Error('ls delete');

                // 7. Reactive window.location & window.history
                if (location.origin !== 'http://localhost' || location.href !== 'http://localhost/') throw new Error('default location: ' + location.href);
                const routerUrl = new URL('/dashboard', location.origin);
                if (routerUrl.href !== 'http://localhost/dashboard') throw new Error('router URL');
                const hashEvents = [];
                window.addEventListener('hashchange', (e) => hashEvents.push([e.oldURL, e.newURL, e instanceof HashChangeEvent]));
                location.hash = '#settings';
                if (location.hash !== '#settings' || location.href !== 'http://localhost/#settings') throw new Error('location.hash: ' + location.href);
                if (hashEvents.length !== 1 || hashEvents[0][0] !== 'http://localhost/' || hashEvents[0][1] !== 'http://localhost/#settings' || !hashEvents[0][2]) {
                  throw new Error('hashchange event mismatch: ' + JSON.stringify(hashEvents));
                }
                const popEvents = [];
                window.addEventListener('popstate', (e) => popEvents.push([e.state, location.pathname, e instanceof PopStateEvent]));
                history.pushState({ step: 1 }, '', '/step-1?x=1');
                history.pushState({ step: 2 }, '', '/step-2');
                if (location.pathname !== '/step-2' || history.state.step !== 2 || history.length < 3) throw new Error('pushState');
                history.back();
                if (location.pathname !== '/step-1' || location.search !== '?x=1' || history.state.step !== 1) throw new Error('history.back');
                if (popEvents.length !== 1 || popEvents[0][0].step !== 1 || !popEvents[0][2]) throw new Error('popstate back');
                history.forward();
                if (location.pathname !== '/step-2' || history.state.step !== 2 || popEvents.length !== 2) throw new Error('history.forward');
                history.replaceState({ step: 99 }, '', '/replaced');
                if (location.pathname !== '/replaced' || history.state.step !== 99) throw new Error('replaceState');

                // 8. DOMMatrix / DOMMatrixReadOnly
                const mat = new DOMMatrix('translate(10px, 20px) scale(2, 3)');
                if (mat.e !== 10 || mat.f !== 20 || mat.a !== 2 || mat.d !== 3 || !mat.is2D) throw new Error('DOMMatrix parse');
                const pt = mat.transformPoint({ x: 5, y: 4 });
                if (pt.x !== 20 || pt.y !== 32) throw new Error('DOMMatrix transformPoint: ' + JSON.stringify(pt));
                const inv = mat.inverse();
                const backPt = inv.transformPoint(pt);
                if (Math.abs(backPt.x - 5) > 1e-6 || Math.abs(backPt.y - 4) > 1e-6) throw new Error('DOMMatrix inverse');

                // 9. HTMLDialogElement, HTMLTemplateElement, HTMLImageElement/Image, HTMLCanvasElement, CSS.supports
                const dlg = document.createElement('dialog');
                document.body.appendChild(dlg);
                if (dlg.open) throw new Error('dialog initial open');
                let closeCount = 0;
                dlg.addEventListener('close', () => closeCount++);
                dlg.showModal();
                if (!dlg.open || !dlg.matches(':modal')) throw new Error('dialog showModal');
                dlg.close('confirmed');
                if (dlg.open || dlg.returnValue !== 'confirmed' || closeCount !== 1) throw new Error('dialog close');

                const tpl = document.createElement('template');
                tpl.innerHTML = '<div class="tpl-child">Inside Template</div>';
                if (!(tpl.content instanceof DocumentFragment) || tpl.content.firstElementChild.className !== 'tpl-child') {
                  throw new Error('template.content failed');
                }

                const img = new Image(120, 80);
                img.src = 'https://example.com/pic.png';
                img.alt = 'Hero';
                if (!(img instanceof HTMLImageElement) || img.width !== 120 || img.height !== 80 || img.getAttribute('src') !== 'https://example.com/pic.png' || !img.complete) {
                  throw new Error('Image constructor failed');
                }

                const canvas = document.createElement('canvas');
                if (canvas.width !== 300 || canvas.height !== 150) throw new Error('canvas defaults');
                canvas.width = 640;
                canvas.height = 480;
                if (canvas.getAttribute('width') !== '640' || canvas.getAttribute('height') !== '480') throw new Error('canvas attr reflect');

                if (!CSS.supports('display', 'flex') || !CSS.supports('display', 'grid')) throw new Error('CSS.supports flex/grid');
                if (CSS.supports('definitely-not-a-css-prop', '123px')) throw new Error('CSS.supports bogus prop should be false');
                if (!CSS.supports('(display: flex) and (gap: 8px)')) throw new Error('CSS.supports condition');
                if (CSS.supports('(display: bogus-value-xyz)')) throw new Error('CSS.supports bogus condition should be false');

                // 10. Headers, FormData, Blob, File, AbortSignal, WheelEvent
                const hdrs = new Headers({ 'Content-Type': 'application/json', 'X-Test': '1' });
                hdrs.append('x-test', '2');
                if (hdrs.get('X-Test') !== '1, 2' || !hdrs.has('content-type')) throw new Error('Headers');
                const fd = new FormData();
                fd.append('k', 'v1');
                fd.append('k', 'v2');
                if (fd.getAll('k').join(',') !== 'v1,v2') throw new Error('FormData');
                const wh = new WheelEvent('wheel', { deltaY: 120, deltaMode: WheelEvent.DOM_DELTA_PIXEL });
                if (wh.deltaY !== 120 || !(wh instanceof MouseEvent)) throw new Error('WheelEvent');
                const abortedSig = AbortSignal.abort('stop');
                let abortThrew = false;
                try { abortedSig.throwIfAborted(); } catch (e) { abortThrew = e === 'stop'; }
                if (!abortThrew) throw new Error('AbortSignal.throwIfAborted');

                'OK';
                "#,
                "test://core-web-apis.js",
            )
            .expect("core web apis suite failed");
        assert_eq!(out, "OK");

        // 11. MessageChannel / MessagePort (addEventListener + start + onmessage)
        rt.eval(
            dom,
            r#"
            globalThis.__mcLog = [];
            const ch = new MessageChannel();
            ch.port2.addEventListener('message', (e) => globalThis.__mcLog.push('listener:' + e.data));
            ch.port2.onmessage = (e) => globalThis.__mcLog.push('onmessage:' + e.data);
            ch.port2.start();
            ch.port1.postMessage('ping');
            "#,
            "test://message-channel.js",
        )
        .expect("eval message channel");
        rt.tick(dom).expect("tick message channel");
        let mc_res = rt
            .eval_string(dom, "globalThis.__mcLog.join('|')", "test://mc-check.js")
            .expect("check mc");
        assert_eq!(mc_res, "listener:ping|onmessage:ping");
    }

    #[test]
    fn snapshot_abi_header_validation_prevents_crash() {
        let base = create_base_snapshot().expect("create base snapshot");
        assert!(base.len() > SNAPSHOT_HEADER_LEN);
        assert_eq!(&base[..8], SNAPSHOT_HEADER_MAGIC);
        let stored_hash = u64::from_le_bytes(base[8..16].try_into().unwrap());
        assert_eq!(stored_hash, snapshot_abi_hash());

        // Legacy / headerless blob -> clean Err
        let mut dom = Dom::new();
        let err_legacy = V8Runtime::from_snapshot_owned(vec![0xDEu8; 64], &mut dom, 800.0, 600.0, 1.0)
            .err()
            .expect("legacy blob must return Err");
        assert!(err_legacy.contains("ABI mismatch"), "unexpected err: {err_legacy}");

        // Truncated blob -> clean Err
        let err_short = V8Runtime::from_snapshot_owned(b"KEELSNP1".to_vec(), &mut dom, 800.0, 600.0, 1.0)
            .err()
            .expect("truncated blob must return Err");
        assert!(err_short.contains("ABI mismatch"), "unexpected err: {err_short}");

        // Valid magic, tampered ABI hash -> clean Err
        let mut stale = base.clone();
        stale[8] ^= 0xFF;
        let err_stale = V8Runtime::from_snapshot_owned(stale.clone(), &mut dom, 800.0, 600.0, 1.0)
            .err()
            .expect("tampered ABI hash must return Err");
        assert!(err_stale.contains("ABI mismatch"), "unexpected err: {err_stale}");

        // extend_snapshot also rejects stale base cleanly
        let err_ext = extend_snapshot(stale, "globalThis.__x = 1;", "ext.js")
            .err()
            .expect("extend_snapshot must reject stale base");
        assert!(err_ext.contains("ABI mismatch"));

        // Valid snapshot boots cleanly and passes full Web API suite!
        let mut rt = V8Runtime::from_snapshot_owned(base, &mut dom, 1024.0, 768.0, 2.0)
            .expect("boot valid snapshot");
        run_core_web_apis_suite(&mut rt, &mut dom);
    }

    #[test]
    fn core_web_apis_fresh_boot() {
        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 1024.0, 768.0, 2.0).expect("boot fresh V8");
        run_core_web_apis_suite(&mut rt, &mut dom);
    }

    #[test]
    fn fetch_data_blob_file_and_local_http_server() {
        // Spin up a real local HTTP/1.1 test server (handles GET, POST echo, chunked, 302 redirect)
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
        let port = listener.local_addr().unwrap().port();
        let server_handle = thread::spawn(move || {
            for _ in 0..5 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("GET /hello") {
                    let body = r#"{"msg":"hello from keel http"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if first_line.starts_with("POST /echo") {
                    let body = req.split("\r\n\r\n").nth(1).unwrap_or("");
                    let resp = format!(
                        "HTTP/1.1 201 Created\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if first_line.starts_with("GET /redirect") {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: /hello\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                } else if first_line.starts_with("GET /chunked") {
                    let resp = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n5\r\nchunk\r\n6\r\n-world\r\n0\r\n\r\n";
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let tmp_file = std::env::temp_dir().join(format!(
            "keel_fetch_test_{}.txt",
            std::process::id()
        ));
        std::fs::write(&tmp_file, "file-uri-content").expect("write temp file");
        let file_url = url::Url::from_file_path(&tmp_file).unwrap().to_string();

        let mut dom = Dom::new();
        let mut rt = V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).expect("boot V8");
        let script = format!(
            r#"
            globalThis.__fetchResult = 'PENDING';
            (async () => {{
              try {{
                // data: URI (base64 + plain)
                const d1 = await fetch('data:application/json;base64,' + btoa('{{"ok":true}}'));
                const d1Json = await d1.json();
                if (!d1.ok || d1Json.ok !== true) throw new Error('data base64 failed');
                const d2 = await fetch('data:text/plain,hello%20keel');
                if (await d2.text() !== 'hello keel') throw new Error('data plain failed');

                // blob: URI
                const b = new Blob(['blob-body'], {{ type: 'text/plain' }});
                const bUrl = URL.createObjectURL(b);
                const br = await fetch(bUrl);
                if (await br.text() !== 'blob-body') throw new Error('blob fetch failed');
                URL.revokeObjectURL(bUrl);

                // file:// URI
                const fr = await fetch({file_url_json});
                if (!fr.ok || await fr.text() !== 'file-uri-content') throw new Error('file fetch failed');

                // http:// GET + clone
                const r1 = await fetch('http://127.0.0.1:{port}/hello');
                const r1Clone = r1.clone();
                const j1 = await r1.json();
                const t1 = await r1Clone.text();
                if (!r1.ok || j1.msg !== 'hello from keel http' || !t1.includes('keel')) throw new Error('http GET failed');

                // http:// POST
                const r2 = await fetch('http://127.0.0.1:{port}/echo', {{
                  method: 'POST',
                  headers: {{ 'Content-Type': 'text/plain' }},
                  body: 'posted-payload',
                }});
                if (r2.status !== 201 || await r2.text() !== 'posted-payload') throw new Error('http POST failed');

                // http:// chunked
                const r3 = await fetch('http://127.0.0.1:{port}/chunked');
                if (await r3.text() !== 'chunk-world') throw new Error('http chunked failed');

                // http:// redirect (consumes 2 server accepts: /redirect -> /hello)
                // Also verify pre-aborted AbortSignal rejects cleanly
                const ac = new AbortController();
                ac.abort();
                let abortedOk = false;
                try {{
                  await fetch('http://127.0.0.1:{port}/hello', {{ signal: ac.signal }});
                }} catch (e) {{
                  abortedOk = e && e.name === 'AbortError';
                }}
                if (!abortedOk) throw new Error('AbortSignal did not reject');

                const r4 = await fetch('http://127.0.0.1:{port}/redirect');
                const j4 = await r4.json();
                if (!r4.redirected || j4.msg !== 'hello from keel http') throw new Error('http redirect failed');

                globalThis.__fetchResult = 'OK';
              }} catch (err) {{
                globalThis.__fetchResult = 'ERR:' + (err && err.stack ? err.stack : String(err));
              }}
            }})();
            "#,
            file_url_json = serde_json::to_string(&file_url).unwrap(),
            port = port,
        );
        rt.eval(&mut dom, &script, "test://fetch.js").expect("eval fetch test");
        rt.wait_for_native_jobs(&mut dom, Duration::from_secs(5))
            .expect("wait for fetch jobs");
        let res = rt
            .eval_string(&mut dom, "globalThis.__fetchResult", "test://fetch-res.js")
            .expect("read fetch result");
        let _ = std::fs::remove_file(&tmp_file);
        let _ = server_handle.join();
        assert_eq!(res, "OK");
    }

    #[test]
    fn fetch_works_from_v8_snapshot_boot() {
        let base = create_base_snapshot().expect("create snapshot");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local server");
        let port = listener.local_addr().unwrap().port();
        let server_handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let body = "snap-http-ok";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let mut dom = Dom::new();
        let mut rt = V8Runtime::from_snapshot_owned(base, &mut dom, 800.0, 600.0, 1.0)
            .expect("boot snapshot");
        let script = format!(
            r#"
            globalThis.__snapFetch = 'PENDING';
            (async () => {{
              const d = await (await fetch('data:text/plain,snap-data')).text();
              const h = await (await fetch('http://127.0.0.1:{port}/ping')).text();
              globalThis.__snapFetch = d + '|' + h;
            }})();
            "#
        );
        rt.eval(&mut dom, &script, "test://snap-fetch.js").unwrap();
        rt.wait_for_native_jobs(&mut dom, Duration::from_secs(5))
            .unwrap();
        let res = rt
            .eval_string(&mut dom, "globalThis.__snapFetch", "test://snap-fetch-res.js")
            .unwrap();
        let _ = server_handle.join();
        assert_eq!(res, "snap-data|snap-http-ok");
    }

    #[test]
    fn form_implicit_submit_and_checkbox_radio_toggle_fresh_and_snapshot() {
        let base = create_base_snapshot().expect("create snapshot");
        for use_snap in [false, true] {
            let mut dom = Dom::new();
            let mut rt = if use_snap {
                V8Runtime::from_snapshot_owned(base.clone(), &mut dom, 800.0, 600.0, 1.0)
                    .expect("boot snapshot")
            } else {
                V8Runtime::new(&mut dom, 800.0, 600.0, 1.0).expect("boot fresh")
            };

            rt.eval(
                &mut dom,
                r#"
                document.body.innerHTML = `
                  <form id="f1">
                    <input id="txt" type="text" value="hello">
                    <input id="cb" type="checkbox">
                    <input id="r1" type="radio" name="grp" value="a" checked>
                    <input id="r2" type="radio" name="grp" value="b">
                    <button id="btn-implicit"><span id="btn-span">Submit</span></button>
                    <button id="btn-type-btn" type="button">NoSubmit</button>
                    <input id="inp-submit" type="submit" value="Go">
                  </form>
                  <button id="btn-ext" form="f1">External Submit</button>
                `;
                globalThis.__submits = [];
                document.getElementById('f1').addEventListener('submit', (e) => {
                  e.preventDefault();
                  globalThis.__submits.push(e.submitter ? e.submitter.id : 'none');
                });

                // Click nested span inside implicit-submit <button>
                document.getElementById('btn-span').click();
                // Click <button type="button"> -> should NOT submit
                document.getElementById('btn-type-btn').click();
                // Click <input type="submit">
                document.getElementById('inp-submit').click();
                // Click external <button form="f1">
                document.getElementById('btn-ext').click();

                // Checkbox toggle + React-like click observation + change/input events
                const cb = document.getElementById('cb');
                globalThis.__cbLog = [];
                cb.addEventListener('click', () => globalThis.__cbLog.push('click:' + cb.checked));
                cb.addEventListener('input', () => globalThis.__cbLog.push('input:' + cb.checked));
                cb.addEventListener('change', () => globalThis.__cbLog.push('change:' + cb.checked));
                cb.click();
                cb.click();

                // Default-prevented checkbox click reverts checked & suppresses change
                const preventOnce = (e) => e.preventDefault();
                cb.addEventListener('click', preventOnce, { once: true });
                cb.click();
                if (cb.checked !== false) throw new Error('prevented checkbox click did not revert');

                // Radio group exclusivity
                const r1 = document.getElementById('r1');
                const r2 = document.getElementById('r2');
                let radioChanges = 0;
                r2.addEventListener('change', () => radioChanges++);
                r2.click();
                if (!r2.checked || r1.checked || radioChanges !== 1) {
                  throw new Error('radio group toggle failed: r1=' + r1.checked + ' r2=' + r2.checked + ' ch=' + radioChanges);
                }

                // Focus text input for Enter key form submit test from Rust
                document.getElementById('txt').focus();
                "#,
                "test://forms.js",
            )
            .expect("eval form test");

            rt.dispatch_keyboard(
                &mut dom,
                "keydown",
                &KeyEventInit {
                    key: "Enter",
                    code: "Enter",
                    ..Default::default()
                },
            )
            .expect("dispatch Enter");

            let submits = rt
                .eval_string(&mut dom, "globalThis.__submits.join(',')", "test://check-submits.js")
                .unwrap();
            assert_eq!(
                submits, "btn-implicit,inp-submit,btn-ext,btn-implicit",
                "use_snap={use_snap}"
            );

            let cb_log = rt
                .eval_string(&mut dom, "globalThis.__cbLog.join('|')", "test://check-cb.js")
                .unwrap();
            assert_eq!(
                cb_log,
                "click:true|input:true|change:true|click:false|input:false|change:false|click:true",
                "use_snap={use_snap}"
            );
        }
    }
}

