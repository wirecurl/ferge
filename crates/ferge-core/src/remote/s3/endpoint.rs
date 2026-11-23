//! What an endpoint's name says: which service it is, and in which region.

/// The region of the endpoint `host`, where its name says it:
/// `s3.eu-central-1.amazonaws.com`, `s3.us-west-004.backblazeb2.com`,
/// Cloudflare R2 (always `auto`).
pub(super) fn region_of_host(host: &str) -> Option<String> {
    let host = host.to_ascii_lowercase();
    if host == "s3.amazonaws.com" || host == "s3-external-1.amazonaws.com" {
        return Some("us-east-1".to_owned());
    }
    if host.ends_with(".r2.cloudflarestorage.com") || host == "r2.cloudflarestorage.com" {
        return Some("auto".to_owned());
    }
    if let Some(rest) = host.strip_suffix(".amazonaws.com") {
        // s3.REGION, s3-REGION, s3.dualstack.REGION, s3-fips.REGION
        let region = rest
            .strip_prefix("s3.dualstack.")
            .or_else(|| rest.strip_prefix("s3-fips.dualstack."))
            .or_else(|| rest.strip_prefix("s3-fips."))
            .or_else(|| rest.strip_prefix("s3."))
            .or_else(|| rest.strip_prefix("s3-"))?;
        return is_region_name(region).then(|| region.to_owned());
    }
    if let Some(rest) = host.strip_suffix(".backblazeb2.com") {
        let region = rest.strip_prefix("s3.")?;
        return is_region_name(region).then(|| region.to_owned());
    }
    None
}

fn is_region_name(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Whether `host` is Amazon's own S3.
pub(super) fn is_aws(host: &str) -> bool {
    host.to_ascii_lowercase().ends_with(".amazonaws.com")
}

/// Whether requests to `bucket` at `host` address it as a virtual host
/// (`bucket.s3.amazonaws.com`) rather than in the path. AWS wants virtual
/// hosts; a bucket name with dots does not match its certificate there,
/// and one with other than lower-case letters, digits and `-` is no host
/// name, so such buckets stay in the path, as everywhere else.
pub(super) fn virtual_host(host: &str, bucket: &str) -> bool {
    is_aws(host)
        && bucket
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// `host` as OpenDAL is to be given it for `bucket`. OpenDAL removes
/// `bucket.` from the start of an endpoint's host (taking it for a virtual
/// host), which would send everything elsewhere: `files.example.org` with
/// the bucket `files` would become `example.org`. Host names do not depend
/// on case, OpenDAL compares with it, and the URL is made lower-case only
/// afterwards, so a host of the other case passes unchanged. `None` if no
/// case helps (a bucket of digits).
pub(super) fn host_for_opendal(host: &str, bucket: &str) -> Option<String> {
    let prefix = format!("{bucket}.");
    [host.to_ascii_lowercase(), host.to_ascii_uppercase()]
        .into_iter()
        .find(|candidate| !candidate.starts_with(&prefix))
}

/// The endpoint for a bucket in `region` when the address names another
/// AWS endpoint: AWS answers for a bucket only in its own region.
pub(super) fn aws_endpoint(region: &str) -> String {
    if region == "us-east-1" {
        "s3.amazonaws.com".to_owned()
    } else {
        format!("s3.{region}.amazonaws.com")
    }
}

/// `scheme://host:port` with IPv6 addresses in brackets.
pub(super) fn base_url(https: bool, host: &str, port: u16) -> String {
    let scheme = if https { "https" } else { "http" };
    let default = if https { 443 } else { 80 };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    if port == default {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regions_from_endpoint_names() {
        for (host, region) in [
            ("s3.amazonaws.com", Some("us-east-1")),
            ("s3.eu-central-1.amazonaws.com", Some("eu-central-1")),
            ("S3-us-west-2.amazonaws.com", Some("us-west-2")),
            ("s3.dualstack.ap-south-1.amazonaws.com", Some("ap-south-1")),
            ("abc123.r2.cloudflarestorage.com", Some("auto")),
            ("s3.us-west-004.backblazeb2.com", Some("us-west-004")),
            ("127.0.0.1", None),
            ("minio.example.org", None),
            ("ec2.eu-central-1.amazonaws.com", None),
        ] {
            assert_eq!(region_of_host(host).as_deref(), region, "{host}");
        }
    }

    #[test]
    fn buckets_with_dots_stay_in_the_path() {
        assert!(virtual_host("s3.eu-central-1.amazonaws.com", "photos"));
        assert!(!virtual_host(
            "s3.eu-central-1.amazonaws.com",
            "photos.example.org"
        ));
        assert!(!virtual_host("127.0.0.1", "photos"));
        assert!(!virtual_host("s3.amazonaws.com", "Old_Bucket"));
        assert_eq!(aws_endpoint("us-east-1"), "s3.amazonaws.com");
        assert_eq!(aws_endpoint("eu-west-3"), "s3.eu-west-3.amazonaws.com");
    }

    #[test]
    fn opendal_keeps_hosts_that_start_with_the_bucket() {
        assert_eq!(
            host_for_opendal("files.example.org", "files").as_deref(),
            Some("FILES.EXAMPLE.ORG")
        );
        assert_eq!(
            host_for_opendal("s3.example.org", "files").as_deref(),
            Some("s3.example.org")
        );
        assert_eq!(host_for_opendal("123.example.org", "123"), None);
    }

    #[test]
    fn base_urls() {
        assert_eq!(
            base_url(true, "s3.amazonaws.com", 443),
            "https://s3.amazonaws.com"
        );
        assert_eq!(base_url(false, "127.0.0.1", 9000), "http://127.0.0.1:9000");
        assert_eq!(base_url(true, "::1", 9443), "https://[::1]:9443");
    }
}
