/// Private delivery provenance; historical absence cannot assert a cache hit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ResponseDelivery {
    #[default]
    Unknown,
    Network,
    LocalCache,
    ValidatedCache,
}
impl ResponseDelivery {
    pub fn transfer_size(self, encoded: u64) -> u64 {
        match self {
            Self::Network => encoded.saturating_add(300),
            Self::ValidatedCache => 300,
            Self::Unknown | Self::LocalCache => 0,
        }
    }
    pub fn delivery_type(self) -> &'static str {
        if self == Self::LocalCache {
            "cache"
        } else {
            ""
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimingHop {
    pub url: String,
    pub allow_origin: Vec<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TimingExposure {
    pub origin: String,
    pub hops: Vec<TimingHop>,
    pub allowed: bool,
}
// Private measured transport phase offsets, in microseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransportTiming {
    #[serde(default)]
    pub encoded_body_size: Option<u64>,
    #[serde(default)]
    pub measured_response: bool,
    #[serde(default)]
    pub worker_start_clock_micros: Option<u64>,
    #[serde(default)]
    pub delivery: ResponseDelivery,
    #[serde(default)]
    pub exposure: Option<TimingExposure>,
    pub dns_start: Option<u64>,
    pub dns_end: Option<u64>,
    pub connect_start: Option<u64>,
    pub connect_end: Option<u64>,
    pub secure_start: Option<u64>,
    pub secure_end: Option<u64>,
    pub request_start: u64,
    pub response_start: u64,
    #[serde(default)]
    pub response_end: Option<u64>,
    pub next_hop_protocol: String,
    /// Status message of the response this snapshot belongs to: the HTTP/1
    /// reason phrase, isomorphic decoded. `None` when the protocol has none
    /// (HTTP/2, HTTP/3), the bytes were not a reason-phrase, or it was longer
    /// than [`MAX_REASON_PHRASE_BYTES`]. Response metadata, not a timestamp; it
    /// rides here only inside the parent, from the transport and the HTTP
    /// cache to the fetch loops. It is never sent to a worker in a snapshot:
    /// the broker IPC encoder and the serializer of the worker-facing timing
    /// metadata clear it, and a readable fetch/XHR response head carries the
    /// status message in its own field.
    #[serde(default)]
    pub reason_phrase: Option<String>,
}

/// Upper bound on a carried reason phrase, in bytes on the wire.
pub const MAX_REASON_PHRASE_BYTES: usize = 1024;

/// Fetch `reason-phrase` token: *( HTAB / SP / VCHAR / obs-text ).
fn reason_phrase_byte(byte: u8) -> bool {
    matches!(byte, b'\t' | b' ' | 0x21..=0x7E | 0x80..=0xFF)
}

/// Isomorphic decode of a received reason phrase; `None` when it is longer
/// than the bound or contains a byte outside the `reason-phrase` grammar.
pub fn decode_reason_phrase(bytes: &[u8]) -> Option<String> {
    (bytes.len() <= MAX_REASON_PHRASE_BYTES && bytes.iter().copied().all(reason_phrase_byte))
        .then(|| bytes.iter().copied().map(char::from).collect())
}

/// Whether `text` is an isomorphic-decoded reason phrase within the bound.
pub fn valid_reason_phrase(text: &str) -> bool {
    let mut length = 0_usize;
    text.chars().all(|character| {
        length += 1;
        length <= MAX_REASON_PHRASE_BYTES
            && u8::try_from(u32::from(character)).is_ok_and(reason_phrase_byte)
    })
}

impl TransportTiming {
    pub fn valid_snapshot(&self) -> bool {
        self.next_hop_protocol.len() <= 64
            && self
                .reason_phrase
                .as_deref()
                .is_none_or(valid_reason_phrase)
            && self.dns_start.zip(self.dns_end).is_none_or(|(a, b)| a <= b)
            && self
                .connect_start
                .zip(self.connect_end)
                .is_none_or(|(a, b)| a <= b)
            && self
                .secure_start
                .zip(self.secure_end)
                .is_none_or(|(a, b)| a <= b)
            && self
                .response_end
                .is_none_or(|end| self.response_start <= end)
            && self.exposure.as_ref().is_none_or(|exposure| {
                exposure.origin.len() <= 65536
                    && exposure.hops.len() <= 21
                    && exposure.hops.iter().all(|hop| {
                        hop.url.len() <= 65536
                            && hop.allow_origin.len() <= 64
                            && hop.allow_origin.iter().all(|value| value.len() <= 65536)
                    })
                    && exposure
                        .hops
                        .iter()
                        .map(|hop| {
                            hop.url.len() + hop.allow_origin.iter().map(String::len).sum::<usize>()
                        })
                        .sum::<usize>()
                        <= 256 * 1024
            })
    }

    pub fn shifted(mut self, offset: u64) -> Self {
        for field in [
            &mut self.dns_start,
            &mut self.dns_end,
            &mut self.connect_start,
            &mut self.connect_end,
            &mut self.secure_start,
            &mut self.secure_end,
            &mut self.response_end,
        ] {
            *field = field.map(|value| value.saturating_add(offset));
        }
        self.request_start = self.request_start.saturating_add(offset);
        self.response_start = self.response_start.saturating_add(offset);
        self
    }
}

#[cfg(test)]
mod delivery_tests {
    use super::*;
    #[test]
    fn reason_phrase_is_bounded_and_limited_to_the_fetch_grammar() {
        assert_eq!(decode_reason_phrase(b"OK").as_deref(), Some("OK"));
        assert_eq!(decode_reason_phrase(b"").as_deref(), Some(""));
        assert_eq!(
            decode_reason_phrase(b"Not\tModified \xE9\xFF").as_deref(),
            Some("Not\tModified \u{e9}\u{ff}")
        );
        for bytes in [&b"a\rb"[..], b"a\nb", b"a\0b", b"a\x7Fb", b"\x1F"] {
            assert_eq!(decode_reason_phrase(bytes), None, "{bytes:?}");
        }
        assert!(decode_reason_phrase(&[b'a'; MAX_REASON_PHRASE_BYTES]).is_some());
        assert_eq!(
            decode_reason_phrase(&[b'a'; MAX_REASON_PHRASE_BYTES + 1]),
            None
        );

        assert!(valid_reason_phrase(""));
        assert!(valid_reason_phrase("Not\tModified \u{e9}\u{ff}"));
        assert!(valid_reason_phrase(
            &"\u{ff}".repeat(MAX_REASON_PHRASE_BYTES)
        ));
        assert!(!valid_reason_phrase(
            &"a".repeat(MAX_REASON_PHRASE_BYTES + 1)
        ));
        for text in ["a\rb", "a\nb", "a\0b", "a\u{7f}b", "\u{100}", "\u{2028}"] {
            assert!(!valid_reason_phrase(text), "{text:?}");
        }

        let mut timing = TransportTiming::default();
        assert!(timing.valid_snapshot());
        timing.reason_phrase = Some("UNICORNSWIN".into());
        assert!(timing.valid_snapshot());
        timing.reason_phrase = Some("split\r\nheader: x".into());
        assert!(!timing.valid_snapshot());
        timing.reason_phrase = Some("a".repeat(MAX_REASON_PHRASE_BYTES + 1));
        assert!(!timing.valid_snapshot());
        // Older peers and stored snapshots omit the field.
        let decoded: TransportTiming = serde_json::from_str(
            r#"{"dns_start":null,"dns_end":null,"connect_start":null,"connect_end":null,"secure_start":null,"secure_end":null,"request_start":0,"response_start":0,"next_hop_protocol":"h2"}"#,
        )
        .unwrap();
        assert_eq!(decoded.reason_phrase, None);
    }
    #[test]
    fn transfer_size_uses_native_delivery_and_fixed_header_accounting() {
        assert_eq!(ResponseDelivery::Network.transfer_size(1024), 1324);
        assert_eq!(ResponseDelivery::ValidatedCache.transfer_size(1024), 300);
        assert_eq!(ResponseDelivery::LocalCache.transfer_size(1024), 0);
        assert_eq!(ResponseDelivery::Unknown.transfer_size(1024), 0);
        assert_eq!(ResponseDelivery::LocalCache.delivery_type(), "cache");
        assert_eq!(ResponseDelivery::ValidatedCache.delivery_type(), "");
        assert_eq!(ResponseDelivery::Network.transfer_size(u64::MAX), u64::MAX);
    }
}
