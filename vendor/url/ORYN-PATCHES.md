# Oryn url patches

Base: url 2.5.8, MIT OR Apache-2.0, https://github.com/servo/rust-url (path `url`).
Source copied from the Cargo registry package; licenses retained. `tests/`, the
package `Cargo.lock` and the two `[[test]]` targets in `Cargo.toml` are not vendored.

- `src/host.rs`, `Host::parse_cow`: an ASCII domain (after percent-decoding) is
  ASCII-lowercased and checked for the empty string and forbidden domain code
  points; UTS 46 processing is applied to non-ASCII domains only. This is the
  URL Standard's "domain to ASCII" for beStrict false, which no longer decodes or
  validates `xn--` labels of an ASCII domain (WPT url/resources/toascii.json and
  IdnaTestV2.json). IPv6, opaque hosts, the ends-in-a-number / IPv4 step and every
  non-ASCII domain are unchanged.

No other file differs from the registry package.
