//! Secret and token redaction helpers for URLs, HTTP errors, RPC payloads, and log text.

use serde_json::Value;

const REDACTED: &str = "<redacted>";

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "tempauth",
    "sig",
    "sv",
    "se",
    "sr",
    "sp",
    "st",
    "skoid",
    "sktid",
    "access_token",
    "refresh_token",
    "id_token",
    "code",
    "code_verifier",
    "state",
    "snthgk",
    "client_secret",
    "$skiptoken",
    "skiptoken",
    "auth",
    "token",
    "apikey",
    "api_key",
];

const SENSITIVE_JSON_KEYS: &[&str] = &[
    "token",
    "access_token",
    "refresh_token",
    "id_token",
    "code",
    "code_verifier",
    "password",
    "secret",
    "client_secret",
    "state",
    "url",
    "upload_url",
    "download_url",
    "notification_url",
    "notificationurl",
    "authorize_url",
    "share_link",
    "authorization",
];

/// Strips embedded `userinfo` (`user:pass@`), redacts every query parameter value
/// while preserving parameter key names, and strips URL fragments.
///
/// Safe on malformed or non-URL strings (falls back to [`sanitize_text`]).
pub fn sanitize_url(raw: &str) -> String {
    let Some(scheme_pos) = raw.find("://") else {
        return sanitize_text(raw);
    };
    let scheme_prefix = &raw[..scheme_pos + 3];
    let rest = &raw[scheme_pos + 3..];

    let (without_frag, has_frag) = match rest.find('#') {
        Some(pos) => (&rest[..pos], true),
        None => (rest, false),
    };
    let (authority_and_path, query) = match without_frag.find('?') {
        Some(pos) => (&without_frag[..pos], Some(&without_frag[pos + 1..])),
        None => (without_frag, None),
    };

    let (authority, path) = match authority_and_path.find('/') {
        Some(pos) => (&authority_and_path[..pos], &authority_and_path[pos..]),
        None => (authority_and_path, ""),
    };

    let sanitized_auth = match authority.rfind('@') {
        Some(at_pos) => format!("{REDACTED}@{}", &authority[at_pos + 1..]),
        None => authority.to_owned(),
    };

    let mut out = String::with_capacity(raw.len());
    out.push_str(scheme_prefix);
    out.push_str(&sanitized_auth);
    out.push_str(path);
    if let Some(q) = query {
        out.push('?');
        for (idx, part) in q.split('&').enumerate() {
            if idx > 0 {
                out.push('&');
            }
            if let Some(eq_pos) = part.find('=') {
                out.push_str(&part[..=eq_pos]);
                out.push_str(REDACTED);
            } else {
                out.push_str(part);
            }
        }
    }
    if has_frag {
        out.push('#');
        out.push_str(REDACTED);
    }
    out
}

/// Formats an HTTP/network error without leaking URL credentials or SAS query strings.
pub fn sanitize_http_error(err_msg: &str, url: Option<&str>) -> String {
    let clean_err = sanitize_text(err_msg);
    match url {
        Some(raw) if !raw.is_empty() => format!("{clean_err} (url={})", sanitize_url(raw)),
        _ => clean_err,
    }
}

/// Scrubs bearer/basic tokens, embedded `user:pass@` URLs, and sensitive query-string
/// parameter values inside free-form log strings.
pub fn sanitize_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let stage1 = scrub_urls_in_text(input);
    let stage2 = scrub_auth_schemes(&stage1);
    scrub_sensitive_kv(&stage2)
}

fn scrub_urls_in_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rem = &input[i..];
        let matched = ["https://", "http://", "odopen://"].iter().find(|&&p| {
            rem.as_bytes()
                .get(..p.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(p.as_bytes()))
        });
        if matched.is_some() {
            let end = rem
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '}' | ','))
                .unwrap_or(rem.len());
            out.push_str(&sanitize_url(&rem[..end]));
            i += end;
        } else if let Some(ch) = rem.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn scrub_auth_schemes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rem = &input[i..];
        let scheme_len = if rem
            .as_bytes()
            .get(..7)
            .is_some_and(|head| head.eq_ignore_ascii_case(b"bearer "))
        {
            Some(7)
        } else if rem
            .as_bytes()
            .get(..6)
            .is_some_and(|head| head.eq_ignore_ascii_case(b"basic "))
        {
            Some(6)
        } else {
            None
        };
        let boundary_ok = i == 0
            || input[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        if let Some(slen) = scheme_len.filter(|_| boundary_ok) {
            out.push_str(&rem[..slen]);
            let rest = &rem[slen..];
            let tok_end = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}'))
                .unwrap_or(rest.len());
            if tok_end > 0 {
                out.push_str(REDACTED);
                i += slen + tok_end;
                continue;
            }
        }
        if let Some(ch) = rem.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn scrub_sensitive_kv(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rem = &input[i..];
        let boundary_ok = i == 0
            || input[..i]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '$');
        if boundary_ok {
            if let Some(&key) = SENSITIVE_QUERY_KEYS.iter().find(|&&k| {
                rem.as_bytes()
                    .get(..k.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(k.as_bytes()))
                    && rem.as_bytes().get(k.len()) == Some(&b'=')
            }) {
                out.push_str(&rem[..=key.len()]);
                out.push_str(REDACTED);
                let val_rest = &rem[key.len() + 1..];
                let val_end = val_rest
                    .find(|c: char| c.is_whitespace() || matches!(c, '&' | ';' | '"' | '\'' | ')' | ']' | '}' | ','))
                    .unwrap_or(val_rest.len());
                i += key.len() + 1 + val_end;
                continue;
            }
        }
        if let Some(ch) = rem.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Parses an FFI RPC JSON payload, redacts sensitive fields, and truncates to 512 bytes.
pub fn sanitize_rpc_params(op: &str, raw_json: &str) -> String {
    const MAX_LEN: usize = 512;
    let Ok(mut val) = serde_json::from_str::<Value>(raw_json) else {
        return format!("op={op} <non-json:{}>", raw_json.len());
    };
    redact_json_value(&mut val);
    let mut encoded = serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_owned());
    if encoded.len() > MAX_LEN {
        let mut end = MAX_LEN;
        while end > 0 && !encoded.is_char_boundary(end) {
            end -= 1;
        }
        encoded.truncate(end);
        encoded.push_str("...");
    }
    encoded
}

fn redact_json_value(val: &mut Value) {
    match val {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let lower = k.to_ascii_lowercase();
                if SENSITIVE_JSON_KEYS.iter().any(|&sk| lower == sk) {
                    *v = Value::String(REDACTED.to_owned());
                } else {
                    redact_json_value(v);
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                redact_json_value(item);
            }
        }
        Value::String(s) if s.contains("://") || s.to_ascii_lowercase().contains("bearer ") => {
            *s = sanitize_text(s);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_url_strips_userinfo_query_values_and_fragment() {
        assert_eq!(
            sanitize_url("https://alice:s3cr3t@contoso.sharepoint.com/path/doc.docx?tempauth=abc123&sig=xyz#frag"),
            "https://<redacted>@contoso.sharepoint.com/path/doc.docx?tempauth=<redacted>&sig=<redacted>#<redacted>"
        );
        assert_eq!(
            sanitize_url("https://graph.microsoft.com/v1.0/me/drive/root"),
            "https://graph.microsoft.com/v1.0/me/drive/root"
        );
    }

    #[test]
    fn sanitize_http_error_and_text_redact_bearer_and_sas_tokens() {
        let raw = "error sending request for url (https://tenant.sharepoint.com/file?tempauth=SECRET_SAS&sig=SIG_VAL): connection reset";
        let clean = sanitize_http_error(
            raw,
            Some("https://tenant.sharepoint.com/file?tempauth=SECRET_SAS&sig=SIG_VAL"),
        );
        assert!(!clean.contains("SECRET_SAS"));
        assert!(!clean.contains("SIG_VAL"));
        assert!(clean.contains("tempauth=<redacted>"));

        let auth_text = "header Authorization: Bearer eyJhbGciOi.payload.sig failed state=csrf_secret";
        let scrubbed = sanitize_text(auth_text);
        assert!(!scrubbed.contains("eyJhbGciOi"));
        assert!(!scrubbed.contains("csrf_secret"));
        assert!(scrubbed.contains("Bearer <redacted>"));
        assert!(scrubbed.contains("state=<redacted>"));
    }

    #[test]
    fn sanitize_rpc_params_redacts_sensitive_keys_and_bounds_length() {
        let raw = r#"{"op":"write","access_token":"tok123","upload_url":"https://x.y/u?sig=abc","path":"a/b.txt"}"#;
        let out = sanitize_rpc_params("write", raw);
        assert!(!out.contains("tok123"));
        assert!(!out.contains("abc"));
        assert!(out.contains("\"access_token\":\"<redacted>\""));
        assert!(out.contains("\"path\":\"a/b.txt\""));
    }

    #[test]
    fn sanitize_text_handles_multibyte_utf8_boundaries_safely() {
        let s = "Échec synchronisation — «Document étendu 🚀» https://x.y/a?token=sec123 café Bearer tok999";
        let clean = sanitize_text(s);
        assert!(clean.contains("Échec synchronisation — «Document étendu 🚀»"));
        assert!(!clean.contains("sec123"));
        assert!(!clean.contains("tok999"));
        assert!(clean.contains("token=<redacted>"));
        assert!(clean.contains("Bearer <redacted>"));
    }
}
