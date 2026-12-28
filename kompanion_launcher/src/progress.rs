//! Sync KOReader reading progress back to the Kindle library via CCat.
//!
//! KOReader writes reading progress into `<book_stem>.sdr/metadata.<ext>.lua`
//! (`percent_finished` in `0.0..=1.0`, and `summary.status = "complete"` when
//! marked finished). When KOReader exits or the launcher unloads, we read that
//! sidecar file and update the matching CCat entry (`percentFinished` in
//! `0.0..=100.0`, `lastAccess`, `displayTags: []` to clear the `"NEW"` badge,
//! and `readState: 2` when finished).

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kompanion_sys::ccat;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReadingProgress {
    /// Percentage read in `0.0..=100.0`, rounded to 2 decimal places.
    pub percent_finished: f64,
    /// True when KOReader marked the book complete or progress reached 100%.
    pub finished: bool,
}

/// Normalize a decoded LIPC book path (e.g. `"/./mnt/us/documents/book.epub"`)
/// into the canonical absolute path stored in CCat's `location` column
/// (`"/mnt/us/documents/book.epub"`).
pub fn normalize_book_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        parts.push(segment);
    }
    if path.starts_with('/') {
        format!("/{}", parts.join("/"))
    } else {
        parts.join("/")
    }
}

/// Locate KOReader's sidecar metadata file for `book_path`.
///
/// Matches KOReader's `DocSettings:getSidecarDir` + `DocSettings.getSidecarFilename`:
/// `<path_without_last_ext>.sdr/metadata.<ext>.lua` (with `metadata._.lua` for
/// extensionless files). If that exact filename is absent inside the `.sdr`
/// directory, falls back to any `metadata.*.lua` (excluding `*.old`) or
/// `metadata.lua` present in that directory.
pub fn find_metadata_file(book_path: &Path) -> Option<PathBuf> {
    let file_name = book_path.file_name()?.to_str()?;
    let parent = book_path.parent().unwrap_or_else(|| Path::new(""));

    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() => (s, e),
        _ => (file_name, "_"),
    };

    let sdr_dir = parent.join(format!("{stem}.sdr"));
    if !sdr_dir.is_dir() {
        return None;
    }

    let primary = sdr_dir.join(format!("metadata.{ext}.lua"));
    if primary.is_file() {
        return Some(primary);
    }

    // Fallback: handle case differences (e.g. .EPUB vs .epub) or renamed formats.
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(&sdr_dir)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            if !path.is_file() {
                return false;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            if name.ends_with(".old") {
                return false;
            }
            name == "metadata.lua" || (name.starts_with("metadata.") && name.ends_with(".lua"))
        })
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}

/// Strip Lua single-line comments (`-- ...`) while preserving `--` inside
/// single- or double-quoted string literals.
fn strip_lua_line_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for line in input.lines() {
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut in_quote: Option<u8> = None;
        let mut end = bytes.len();
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = in_quote {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == q {
                    in_quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                in_quote = Some(b);
            } else if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
                end = i;
                break;
            }
            i += 1;
        }
        out.push_str(&line[..end]);
        out.push('\n');
    }
    out
}

/// Parse a top-level Lua table entry value or nested `summary` table by walking
/// the comment-stripped source while tracking `{`/`}` nesting depth and string
/// literals. Works identically for pretty-printed multi-line and compact
/// single-line Lua tables.
fn parse_top_level_fields(cleaned: &str) -> (Option<f64>, bool) {
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut depth: i32 = 0;
    let mut in_summary_at_depth: Option<i32> = None;
    let mut percent: Option<f64> = None;
    let mut summary_complete = false;

    while i < len {
        let b = bytes[i];

        // Skip string literals outside of key/value matching below.
        if b == b'"' || b == b'\'' {
            i = skip_lua_string(bytes, i);
            continue;
        }

        if b == b'{' {
            depth += 1;
            i += 1;
            continue;
        }

        if b == b'}' {
            if in_summary_at_depth == Some(depth) {
                in_summary_at_depth = None;
            }
            depth -= 1;
            i += 1;
            continue;
        }

        // Match `["key"] = ...`, `['key'] = ...`, or bare `key = ...`.
        if depth == 1 || in_summary_at_depth == Some(depth) {
            if let Some((key, after_eq)) = match_table_key_eq(cleaned, i) {
                if depth == 1 && key == "percent_finished" {
                    let rest = cleaned[after_eq..].trim_start();
                    let token = rest
                        .split(|c: char| c == ',' || c == ';' || c == '}' || c.is_whitespace())
                        .next()
                        .unwrap_or("");
                    if let Ok(val) = token.parse::<f64>() {
                        if val.is_finite() {
                            percent = Some(val);
                        }
                    }
                    i = after_eq;
                    continue;
                }
                if depth == 1 && key == "summary" {
                    let rest_start = skip_ws(bytes, after_eq);
                    if rest_start < len && bytes[rest_start] == b'{' {
                        depth += 1;
                        in_summary_at_depth = Some(depth);
                        i = rest_start + 1;
                        continue;
                    }
                }
                if in_summary_at_depth == Some(depth) && key == "status" {
                    let rest = cleaned[after_eq..].trim_start();
                    if rest.starts_with("\"complete\"") || rest.starts_with("'complete'") {
                        summary_complete = true;
                    }
                    i = after_eq;
                    continue;
                }
            }
        }

        i += 1;
    }

    (percent, summary_complete)
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn skip_lua_string(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

/// If `s[pos..]` starts with `["<ident>"] =`, `['<ident>'] =`, or `<ident> =`
/// (with `<ident>` not preceded by an identifier character), return `(ident, index_after_eq)`.
fn match_table_key_eq(s: &str, pos: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    if pos >= len {
        return None;
    }

    let (key, mut idx) = if bytes[pos] == b'[' {
        let q_pos = skip_ws(bytes, pos + 1);
        if q_pos >= len || (bytes[q_pos] != b'"' && bytes[q_pos] != b'\'') {
            return None;
        }
        let quote = bytes[q_pos];
        let key_start = q_pos + 1;
        let mut k = key_start;
        while k < len && bytes[k] != quote && bytes[k] != b'\\' {
            k += 1;
        }
        if k >= len || bytes[k] != quote {
            return None;
        }
        let close = skip_ws(bytes, k + 1);
        if close >= len || bytes[close] != b']' {
            return None;
        }
        (&s[key_start..k], close + 1)
    } else if bytes[pos].is_ascii_alphabetic() || bytes[pos] == b'_' {
        if pos > 0 && (bytes[pos - 1].is_ascii_alphanumeric() || bytes[pos - 1] == b'_') {
            return None;
        }
        let mut k = pos + 1;
        while k < len && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_') {
            k += 1;
        }
        (&s[pos..k], k)
    } else {
        return None;
    };

    idx = skip_ws(bytes, idx);
    if idx < len && bytes[idx] == b'=' && bytes.get(idx + 1) != Some(&b'=') {
        Some((key, idx + 1))
    } else {
        None
    }
}

/// Parse `percent_finished` and `summary.status` from a KOReader
/// `metadata.<ext>.lua` document.
pub fn parse_metadata_lua(content: &str) -> Option<ReadingProgress> {
    let cleaned = strip_lua_line_comments(content);
    let (raw_fraction, summary_complete) = parse_top_level_fields(&cleaned);

    let fraction = if summary_complete {
        1.0
    } else {
        raw_fraction?
    };

    let clamped = fraction.clamp(0.0, 1.0);
    let percent_finished = (clamped * 10_000.0).round() / 100.0;
    let finished = summary_complete || percent_finished >= 100.0;

    Some(ReadingProgress {
        percent_finished,
        finished,
    })
}

/// Read KOReader's saved progress for `book_path` and write it back to CCat.
///
/// Best effort: returns `true` if CCat accepted the update, `false` otherwise.
/// Never panics or propagates errors to the caller.
pub fn sync_book_progress(book_path: &str) -> bool {
    let normalized = normalize_book_path(book_path);
    let Some(metadata_path) = find_metadata_file(Path::new(&normalized)) else {
        log::debug!("No KOReader metadata file found for {}", normalized);
        return false;
    };

    let content = match std::fs::read_to_string(&metadata_path) {
        Ok(c) => c,
        Err(e) => {
            log::warn!(
                "Failed to read KOReader metadata {}: {}",
                metadata_path.display(),
                e
            );
            return false;
        }
    };

    let Some(progress) = parse_metadata_lua(&content) else {
        log::debug!(
            "No reading progress found in {}",
            metadata_path.display()
        );
        return false;
    };

    let Some(uuid) = ccat::query_uuid_by_location(&normalized) else {
        log::warn!("No CCat library entry found for {}", normalized);
        return false;
    };

    let last_access = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let rc = ccat::update_reading_progress(
        &uuid,
        progress.percent_finished,
        last_access,
        progress.finished,
    );
    if rc == 0 {
        log::info!(
            "Synced reading progress ({:.2}%, finished={}) for {}",
            progress.percent_finished,
            progress.finished,
            normalized
        );
        true
    } else {
        log::warn!("CCat rejected reading progress update for {}", normalized);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// Serialize tests that mutate process-global `KOMPANION_CCAT_PORT` and
    /// `KOMPANION_SESSION_TOKEN_PATH`.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "kompanion_progress_{label}_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_normalize_book_path() {
        assert_eq!(
            normalize_book_path("/./mnt/us/documents/book.epub"),
            "/mnt/us/documents/book.epub"
        );
        assert_eq!(
            normalize_book_path("/mnt/us//documents/./vol.1.epub"),
            "/mnt/us/documents/vol.1.epub"
        );
        assert_eq!(
            normalize_book_path("/mnt/us/documents/My Book.pdf"),
            "/mnt/us/documents/My Book.pdf"
        );
    }

    #[test]
    fn test_find_metadata_file_various_extensions() {
        let root = make_temp_dir("exts");

        for (book_name, sdr_name, meta_name) in [
            ("novel.epub", "novel.sdr", "metadata.epub.lua"),
            ("paper.pdf", "paper.sdr", "metadata.pdf.lua"),
            ("comic.cbz", "comic.sdr", "metadata.cbz.lua"),
            ("story.fb2.zip", "story.fb2.sdr", "metadata.zip.lua"),
            ("vol.1.EPUB", "vol.1.sdr", "metadata.EPUB.lua"),
            ("README", "README.sdr", "metadata._.lua"),
        ] {
            let book = root.join(book_name);
            let sdr = root.join(sdr_name);
            std::fs::write(&book, b"x").unwrap();
            std::fs::create_dir_all(&sdr).unwrap();
            let meta = sdr.join(meta_name);
            std::fs::write(&meta, "return { [\"percent_finished\"] = 0.5 }\n").unwrap();

            assert_eq!(find_metadata_file(&book), Some(meta), "book={book_name}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_find_metadata_file_fallback_ignores_old() {
        let root = make_temp_dir("fallback");
        let book = root.join("book.cbz");
        let sdr = root.join("book.sdr");
        std::fs::write(&book, b"x").unwrap();
        std::fs::create_dir_all(&sdr).unwrap();
        std::fs::write(sdr.join("metadata.cbz.lua.old"), "old").unwrap();
        let actual = sdr.join("metadata.lua");
        std::fs::write(&actual, "return { [\"percent_finished\"] = 0.2 }\n").unwrap();

        assert_eq!(find_metadata_file(&book), Some(actual));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_find_metadata_file_missing_sdr_returns_none() {
        let root = make_temp_dir("missing");
        let book = root.join("unopened.epub");
        std::fs::write(&book, b"x").unwrap();

        assert_eq!(find_metadata_file(&book), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_parse_metadata_lua_in_progress() {
        let lua = r#"-- we can read Lua syntax here!
return {
    ["doc_path"] = "/mnt/us/documents/book.epub",
    ["percent_finished"] = 0.42374,
    ["summary"] = {
        ["modified"] = "2026-08-01",
        ["status"] = "reading",
    },
}
"#;
        assert_eq!(
            parse_metadata_lua(lua),
            Some(ReadingProgress {
                percent_finished: 42.37,
                finished: false,
            })
        );
    }

    #[test]
    fn test_parse_metadata_lua_complete_status_overrides_percent() {
        let lua = r#"return {
    ["percent_finished"] = 0.96,
    ["summary"] = {
        ["status"] = "complete",
    },
}
"#;
        assert_eq!(
            parse_metadata_lua(lua),
            Some(ReadingProgress {
                percent_finished: 100.0,
                finished: true,
            })
        );
    }

    #[test]
    fn test_parse_metadata_lua_100_percent_marks_finished() {
        let lua = r#"return {
    ["percent_finished"] = 1,
}
"#;
        assert_eq!(
            parse_metadata_lua(lua),
            Some(ReadingProgress {
                percent_finished: 100.0,
                finished: true,
            })
        );
    }

    #[test]
    fn test_parse_metadata_lua_clamping_scientific_and_comments() {
        let sci = "return {\n -- [\"percent_finished\"] = 0.99,\n [\"percent_finished\"] = 5.5e-2,\n}\n";
        assert_eq!(
            parse_metadata_lua(sci),
            Some(ReadingProgress {
                percent_finished: 5.5,
                finished: false,
            })
        );

        let over = "return { [\"percent_finished\"] = 1.5 }\n";
        assert_eq!(
            parse_metadata_lua(over),
            Some(ReadingProgress {
                percent_finished: 100.0,
                finished: true,
            })
        );

        let under = "return { [\"percent_finished\"] = -0.2 }\n";
        assert_eq!(
            parse_metadata_lua(under),
            Some(ReadingProgress {
                percent_finished: 0.0,
                finished: false,
            })
        );
    }

    #[test]
    fn test_parse_metadata_lua_ignores_nested_percent_finished() {
        let lua = r#"return {
    ["nested"] = {
        ["percent_finished"] = 0.88,
    },
}
"#;
        assert_eq!(parse_metadata_lua(lua), None);
    }

    #[derive(Debug, Clone)]
    struct RecordedRequest {
        path: String,
        raw_headers: String,
        body: Value,
    }

    struct FakeCcat {
        port: u16,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeCcat {
        fn start(
            expected_requests: usize,
            query_response: String,
            change_response: String,
        ) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let requests_bg = Arc::clone(&requests);

            let handle = std::thread::spawn(move || {
                let _ = listener.set_nonblocking(true);
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut served = 0;

                while served < expected_requests && std::time::Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut conn, _)) => {
                            served += 1;
                            let _ = conn.set_nonblocking(false);
                            let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                            let mut buf = Vec::new();
                            let mut chunk = [0u8; 4096];
                            let mut header_end = None;
                            let mut content_len = 0usize;
                            loop {
                                match conn.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        buf.extend_from_slice(&chunk[..n]);
                                        if header_end.is_none() {
                                            if let Some(pos) =
                                                buf.windows(4).position(|w| w == b"\r\n\r\n")
                                            {
                                                header_end = Some(pos + 4);
                                                let headers = String::from_utf8_lossy(&buf[..pos]);
                                                for line in headers.lines() {
                                                    if let Some((k, v)) = line.split_once(':') {
                                                        if k.eq_ignore_ascii_case("content-length")
                                                        {
                                                            content_len =
                                                                v.trim().parse().unwrap_or(0);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        if let Some(he) = header_end {
                                            if buf.len() >= he + content_len {
                                                break;
                                            }
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }

                            let raw = String::from_utf8_lossy(&buf);
                            let (raw_headers, raw_body) = raw.split_once("\r\n\r\n").unwrap();
                            let req_line = raw_headers.lines().next().unwrap_or("");
                            let path = req_line
                                .split_whitespace()
                                .nth(1)
                                .unwrap_or("")
                                .to_string();
                            let body: Value =
                                serde_json::from_str(raw_body).unwrap_or(Value::Null);

                            let response_body = if path == "/query" {
                                &query_response
                            } else {
                                &change_response
                            };

                            requests_bg.lock().unwrap().push(RecordedRequest {
                                path,
                                raw_headers: raw_headers.to_string(),
                                body,
                            });

                            let reply = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                response_body.len(),
                                response_body
                            );
                            let _ = conn.write_all(reply.as_bytes());
                            let _ = conn.flush();
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                port,
                requests,
                handle: Some(handle),
            }
        }

        fn finish(mut self) -> Vec<RecordedRequest> {
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            self.requests.lock().unwrap().clone()
        }
    }

    #[test]
    fn test_sync_book_progress_end_to_end_in_progress() {
        let _guard = ENV_LOCK.lock().unwrap();
        let root = make_temp_dir("e2e_reading");
        let book = root.join("sample.epub");
        let sdr = root.join("sample.sdr");
        let token_file = root.join("session_token");

        std::fs::write(&book, b"epub").unwrap();
        std::fs::create_dir_all(&sdr).unwrap();
        std::fs::write(
            sdr.join("metadata.epub.lua"),
            "return {\n [\"percent_finished\"] = 0.635,\n}\n",
        )
        .unwrap();
        std::fs::write(&token_file, "tok-abc-123\n").unwrap();

        let fake = FakeCcat::start(
            2,
            r#"{"values":[{"uuid":"archived-id","isArchived":true},{"uuid":"book-uuid-1","isArchived":false}]}"#
                .to_string(),
            r#"{"ok":true,"changes":1,"type":"ChangeResponse"}"#.to_string(),
        );
        std::env::set_var("KOMPANION_CCAT_PORT", fake.port.to_string());
        std::env::set_var("KOMPANION_SESSION_TOKEN_PATH", &token_file);

        // Pass the `/./...` shape that decode_go_path produces from LIPC go URIs.
        let go_decoded = format!("/.{}", book.display());
        let ok = sync_book_progress(&go_decoded);

        std::env::remove_var("KOMPANION_CCAT_PORT");
        std::env::remove_var("KOMPANION_SESSION_TOKEN_PATH");

        let recorded = fake.finish();
        let _ = std::fs::remove_dir_all(&root);

        assert!(ok);
        assert_eq!(recorded.len(), 2);

        assert_eq!(recorded[0].path, "/query");
        assert!(recorded[0]
            .raw_headers
            .contains("AuthToken: tok-abc-123"));
        assert_eq!(
            recorded[0].body["filter"]["Equals"]["value"],
            book.display().to_string()
        );

        assert_eq!(recorded[1].path, "/change");
        assert!(recorded[1]
            .raw_headers
            .contains("AuthToken: tok-abc-123"));
        assert_eq!(recorded[1].body["type"], "ChangeRequest");
        assert_eq!(recorded[1].body["contentSource"], "OnDevice");
        let update = &recorded[1].body["commands"][0]["update"];
        assert_eq!(update["uuid"], "book-uuid-1");
        assert_eq!(update["percentFinished"], 63.5);
        assert!(update["lastAccess"].as_u64().unwrap_or(0) > 0);
        assert_eq!(update["displayTags"], serde_json::json!([]));
        assert!(update.get("readState").is_none());
    }

    #[test]
    fn test_sync_book_progress_end_to_end_finished_pdf() {
        let _guard = ENV_LOCK.lock().unwrap();
        let root = make_temp_dir("e2e_finished");
        let book = root.join("manual.pdf");
        let sdr = root.join("manual.sdr");
        let token_file = root.join("session_token");

        std::fs::write(&book, b"pdf").unwrap();
        std::fs::create_dir_all(&sdr).unwrap();
        std::fs::write(
            sdr.join("metadata.pdf.lua"),
            "return {\n [\"percent_finished\"] = 0.98,\n [\"summary\"] = {\n [\"status\"] = \"complete\",\n },\n}\n",
        )
        .unwrap();
        std::fs::write(&token_file, "tok-done\n").unwrap();

        let fake = FakeCcat::start(
            2,
            r#"{"values":[{"uuid":"pdf-uuid-9"}]}"#.to_string(),
            r#"{"ok":true,"changes":1,"type":"ChangeResponse"}"#.to_string(),
        );
        std::env::set_var("KOMPANION_CCAT_PORT", fake.port.to_string());
        std::env::set_var("KOMPANION_SESSION_TOKEN_PATH", &token_file);

        let ok = sync_book_progress(book.to_str().unwrap());

        std::env::remove_var("KOMPANION_CCAT_PORT");
        std::env::remove_var("KOMPANION_SESSION_TOKEN_PATH");

        let recorded = fake.finish();
        let _ = std::fs::remove_dir_all(&root);

        assert!(ok);
        assert_eq!(recorded.len(), 2);
        let update = &recorded[1].body["commands"][0]["update"];
        assert_eq!(update["uuid"], "pdf-uuid-9");
        assert_eq!(update["percentFinished"], 100.0);
        assert_eq!(update["displayTags"], serde_json::json!([]));
        assert_eq!(update["readState"], 2);
    }

    #[test]
    fn test_sync_book_progress_not_in_library_skips_change() {
        let _guard = ENV_LOCK.lock().unwrap();
        let root = make_temp_dir("e2e_missing_ccat");
        let book = root.join("unlisted.epub");
        let sdr = root.join("unlisted.sdr");

        std::fs::write(&book, b"epub").unwrap();
        std::fs::create_dir_all(&sdr).unwrap();
        std::fs::write(
            sdr.join("metadata.epub.lua"),
            "return { [\"percent_finished\"] = 0.25 }\n",
        )
        .unwrap();

        let fake = FakeCcat::start(
            1,
            r#"{"values":[]}"#.to_string(),
            r#"{"ok":true}"#.to_string(),
        );
        std::env::set_var("KOMPANION_CCAT_PORT", fake.port.to_string());

        let ok = sync_book_progress(book.to_str().unwrap());

        std::env::remove_var("KOMPANION_CCAT_PORT");

        let recorded = fake.finish();
        let _ = std::fs::remove_dir_all(&root);

        assert!(!ok);
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].path, "/query");
    }
}
