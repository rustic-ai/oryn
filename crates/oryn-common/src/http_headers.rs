//! Header rules shared by Web API guards and the parent IPC boundary.

pub fn forbidden_request_header(name: &str, value: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "accept-charset"
            | "accept-encoding"
            | "access-control-request-headers"
            | "access-control-request-method"
            | "connection"
            | "content-length"
            | "cookie"
            | "cookie2"
            | "date"
            | "dnt"
            | "expect"
            | "host"
            | "keep-alive"
            | "origin"
            | "referer"
            | "set-cookie"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "via"
    ) || name.starts_with("proxy-")
        || name.starts_with("sec-")
        || (matches!(
            name.as_str(),
            "x-http-method" | "x-http-method-override" | "x-method-override"
        ) && value.split(',').any(|method| {
            matches!(
                method
                    .trim_matches([' ', '\t'])
                    .to_ascii_uppercase()
                    .as_str(),
                "CONNECT" | "TRACE" | "TRACK"
            )
        }))
}

/// The default `User-Agent` value (Fetch): sent on every request that has no
/// `User-Agent` header of its own, and returned by `navigator.userAgent` in
/// windows and workers. One constant for every machine: fixed platform token,
/// no real OS version, CPU architecture or build number. It contains neither
/// "Chrome" nor "WebKit", so the navigator compatibility mode is Gecko.
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Oryn/0.1";

/// HTML `navigator.appVersion`: the part of the default `User-Agent` value
/// after "Mozilla/" when that value starts with "Mozilla/5.0 (", else the
/// empty string.
pub fn navigator_app_version(user_agent: &str) -> &str {
    if user_agent.starts_with("Mozilla/5.0 (") {
        &user_agent["Mozilla/".len()..]
    } else {
        ""
    }
}

pub fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

pub fn valid_header_value(value: &str) -> bool {
    !value.bytes().any(|byte| matches!(byte, 0 | 10 | 13))
}

fn unsafe_request_header_byte(byte: u8) -> bool {
    matches!(byte, 0..=8 | 11..=12 | 14..=31 | 127) || b"\"():<>?@[\\]{}".contains(&byte)
}

pub fn safelisted_request_header(name: &str, value: &str) -> bool {
    if value.len() > 128 {
        return false;
    }
    match name.to_ascii_lowercase().as_str() {
        "accept" => !value.bytes().any(unsafe_request_header_byte),
        "accept-language" | "content-language" => value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b" *,-.;=".contains(&byte)),
        "content-type" => {
            !value.bytes().any(unsafe_request_header_byte)
                && matches!(
                    value
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase()
                        .as_str(),
                    "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
                )
        }
        "range" => {
            let Some(range) = value.strip_prefix("bytes=") else {
                return false;
            };
            let Some((start, end)) = range.split_once('-') else {
                return false;
            };
            if start.is_empty()
                || !start.bytes().all(|byte| byte.is_ascii_digit())
                || !end.bytes().all(|byte| byte.is_ascii_digit())
            {
                return false;
            }
            // Compare decimal integers without overflowing for large ranges.
            let start = start.trim_start_matches('0');
            let end_number = end.trim_start_matches('0');
            end.is_empty() || (end_number.len(), end_number) >= (start.len(), start)
        }
        _ => false,
    }
}

/// Request-no-cors excludes privileged Range even though Range is CORS safelisted.
pub fn no_cors_request_header(name: &str, value: &str) -> bool {
    !name.eq_ignore_ascii_case("range") && safelisted_request_header(name, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_owned_headers_and_method_overrides_are_blocked() {
        for name in [
            "Host",
            "Cookie",
            "Origin",
            "Content-Length",
            "Sec-Fetch-Site",
            "Proxy-Authorization",
        ] {
            assert!(forbidden_request_header(name, "value"), "{name}");
        }
        assert!(forbidden_request_header(
            "X-HTTP-Method-Override",
            "PATCH, trace"
        ));
        assert!(!forbidden_request_header("X-HTTP-Method-Override", "PATCH"));
        assert!(!forbidden_request_header(
            "Authorization",
            "Bearer author-token"
        ));
        assert!(!forbidden_request_header(
            "X-Application-Token",
            "author-token"
        ));
    }

    #[test]
    fn default_user_agent_is_a_plain_header_value_and_not_an_author_restriction() {
        assert_eq!(
            DEFAULT_USER_AGENT,
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Oryn/0.1"
        );
        assert!(valid_header_value(DEFAULT_USER_AGENT));
        // Printable ASCII without quotes or backslashes: safe in a header and
        // inside the single-quoted literal of the Window bootstrap script.
        assert!(
            DEFAULT_USER_AGENT
                .bytes()
                .all(|byte| matches!(byte, 0x20..=0x7E) && !b"'\"\\".contains(&byte))
        );
        assert_eq!(
            navigator_app_version(DEFAULT_USER_AGENT),
            "5.0 (Macintosh; Intel Mac OS X 10_15_7) Oryn/0.1"
        );
        assert_eq!(navigator_app_version("Oryn/0.1"), "");
        assert_eq!(navigator_app_version("Mozilla/4.0 (compatible)"), "");
        // Navigator compatibility mode: neither Chrome nor WebKit, so Gecko.
        assert!(!DEFAULT_USER_AGENT.contains("Chrome"));
        assert!(!DEFAULT_USER_AGENT.contains("WebKit"));
        // Script may set User-Agent (not a forbidden request-header name), and
        // doing so on a cross-origin request needs a preflight (not safelisted).
        assert!(!forbidden_request_header("User-Agent", "TEST"));
        assert!(!safelisted_request_header("User-Agent", "TEST"));
    }

    #[test]
    fn ipc_header_validation_rejects_injection() {
        assert!(!valid_header_name("bad name"));
        assert!(!valid_header_name(""));
        for value in ["a\r\nb: c", "a\0b", "a\nb"] {
            assert!(!valid_header_value(value));
        }
        assert!(valid_header_name("x-application-token"));
        assert!(valid_header_value("visible\tvalue"));
    }
}
