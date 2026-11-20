//! Shared active mixed-content admission for native local and parent loaders.
fn trustworthy(value: &str) -> bool {
    url::Url::parse(value).is_ok_and(|url| {
        matches!(url.scheme(), "https" | "wss")
            || url.host_str().is_some_and(|host| {
                host == "localhost"
                    || host.ends_with(".localhost")
                    || host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            })
    })
}
pub(crate) fn enforce(source: &str, target: &url::Url) -> Result<(), String> {
    enforce_inherited(source, &[], target)
}
/// Mixed Content "does settings prohibit mixed security contexts", for
/// requesters that have no network URL of their own. `source` is the
/// requester's URL or serialized origin, exactly as `enforce` takes it;
/// `inherited` lists the requester's native origin and the URL of its
/// top-level document (always an ancestor, or the creator's for a worker).
/// A data:, blob:, about: or opaque requester prohibits mixed content when any
/// of them is potentially trustworthy. An http(s) requester is judged by
/// `source` alone, so this never admits a request `enforce` would block.
pub(crate) fn enforce_inherited(
    source: &str,
    inherited: &[&str],
    target: &url::Url,
) -> Result<(), String> {
    let network = url::Url::parse(source)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https" | "ws" | "wss"));
    if (trustworthy(source) || (!network && inherited.iter().any(|value| trustworthy(value))))
        && matches!(target.scheme(), "http" | "ws")
        && !trustworthy(target.as_str())
    {
        return Err(format!(
            "active mixed content blocked: {source} -> {target}"
        ));
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    #[test]
    fn local_and_parent_admission_share_trustworthy_loopback_rules() {
        assert!(
            super::enforce(
                "https://secure.test",
                &url::Url::parse("http://other.test/x").unwrap()
            )
            .is_err()
        );
        assert!(
            super::enforce(
                "https://secure.test",
                &url::Url::parse("http://127.0.0.1/x").unwrap()
            )
            .is_ok()
        );
        assert!(
            super::enforce(
                "http://public.test",
                &url::Url::parse("http://other.test/x").unwrap()
            )
            .is_ok()
        );
    }
    #[test]
    fn local_scheme_and_opaque_requesters_inherit_the_secure_ancestor() {
        let insecure = url::Url::parse("http://other.test/x").unwrap();
        let socket = url::Url::parse("ws://other.test/x").unwrap();
        let secure_top = ["null", "https://top.test/page"];
        // data: frame or worker, opaque origin, srcdoc and blob: under an https top.
        for source in [
            "data:text/html,x",
            "null",
            "about:srcdoc",
            "about:blank",
            "blob:https://top.test/0b6f0d0e-0000-4000-8000-000000000000",
        ] {
            assert!(super::enforce(source, &insecure).is_ok(), "{source}");
            assert!(super::enforce_inherited(source, &secure_top, &insecure).is_err());
            assert!(super::enforce_inherited(source, &secure_top, &socket).is_err());
            // The requester's own trustworthy origin is enough.
            assert!(super::enforce_inherited(source, &["https://top.test"], &insecure).is_err());
            // Nothing trustworthy to inherit: unchanged.
            assert!(
                super::enforce_inherited(source, &["null", "http://top.test/"], &insecure).is_ok()
            );
            // Secure and loopback targets stay admitted.
            for target in ["https://other.test/x", "http://127.0.0.1/x", "data:,x"] {
                let target = url::Url::parse(target).unwrap();
                assert!(super::enforce_inherited(source, &secure_top, &target).is_ok());
            }
        }
        // A requester with a network URL is judged by that URL alone.
        assert!(super::enforce_inherited("http://public.test/", &secure_top, &insecure).is_ok());
        assert!(super::enforce_inherited("http://public.test", &secure_top, &insecure).is_ok());
        assert!(super::enforce_inherited("https://secure.test/", &[], &insecure).is_err());
        assert!(
            super::enforce_inherited("https://secure.test/", &["http://top.test/"], &insecure)
                .is_err()
        );
    }
}
