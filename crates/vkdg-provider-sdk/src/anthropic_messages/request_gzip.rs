//! Request encoding support belongs to the destination, not the client's wire format.

/// Only the official Anthropic Messages endpoint is known to accept gzip uploads.
/// Compatible hosts, OAuth/token routes and other providers are not assumed to support it.
pub fn supports_request_gzip(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("api.anthropic.com")
            && url.port_or_known_default() == Some(443)
            && url.path() == "/v1/messages"
            && url.username().is_empty()
            && url.password().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::supports_request_gzip;

    // Refutes substring/suffix host checks and treating every Anthropic-compatible URL alike.
    #[test]
    fn request_gzip_requires_the_official_inference_destination() {
        for url in [
            "https://api.anthropic.com/v1/messages",
            "https://api.anthropic.com:443/v1/messages?beta=true",
        ] {
            assert!(supports_request_gzip(url), "{url}");
        }
        for url in [
            "http://api.anthropic.com/v1/messages",
            "https://api.anthropic.com:444/v1/messages",
            "https://api.anthropic.com.evil.test/v1/messages",
            "https://api.anthropic.com@evil.test/v1/messages",
            "https://evil.test/api.anthropic.com/v1/messages",
            "https://user@api.anthropic.com/v1/messages",
            "https://api.anthropic.com/v1/oauth/token",
            "https://api.anthropic.com/v1/models",
            "https://compatible.test/v1/messages",
            "https://api.openai.com/v1/chat/completions",
            "not a URL",
        ] {
            assert!(!supports_request_gzip(url), "{url}");
        }
    }
}
