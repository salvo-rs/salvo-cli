//! Files in S3 or compatible storage, such as MinIO and Cloudflare R2.
//!
//! Prefer `upload_url` and `download_url` for browsers: the file then never passes through this server.

use std::fmt::{self, Display};
use std::time::Duration;

use aws_sdk_s3::Client;
use aws_sdk_s3::config::{
    Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
};
use aws_sdk_s3::error::DisplayErrorContext;
use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::primitives::ByteStream;

/// Cheap to clone.
#[derive(Debug, Clone)]
pub struct S3 {
    client: Client,
    bucket: String,
}

pub struct Settings {
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    /// `None` for AWS.
    pub endpoint: Option<String>,
    /// `endpoint/bucket/key` instead of `bucket.endpoint/key`.
    pub path_style: bool,
}

/// What went wrong, for the log. Do not show it to clients.
#[derive(Debug)]
pub struct S3Error(String);

impl Display for S3Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "s3: {}", self.0)
    }
}

impl std::error::Error for S3Error {}

fn failed(error: impl std::error::Error) -> S3Error {
    S3Error(DisplayErrorContext(error).to_string())
}

impl S3 {
    /// Reads the `S3_*` variables. Does not connect.
    pub fn from_env() -> Result<Self, String> {
        let optional = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        let required = |name: &str| optional(name).ok_or_else(|| format!("{name} is not set"));
        Ok(Self::new(Settings {
            bucket: required("S3_BUCKET")?,
            region: required("S3_REGION")?,
            access_key_id: required("S3_ACCESS_KEY_ID")?,
            secret_access_key: required("S3_SECRET_ACCESS_KEY")?,
            endpoint: optional("S3_ENDPOINT"),
            path_style: optional("S3_PATH_STYLE").is_some_and(|value| value == "true"),
        }))
    }

    pub fn new(settings: Settings) -> Self {
        let credentials = Credentials::new(
            settings.access_key_id,
            settings.secret_access_key,
            None,
            None,
            "settings",
        );
        let mut config = aws_sdk_s3::Config::builder()
            .region(Region::new(settings.region))
            .credentials_provider(credentials)
            .force_path_style(settings.path_style)
            // Many compatible services reject the checksums that AWS accepts by default.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired);
        if let Some(endpoint) = settings.endpoint {
            config = config.endpoint_url(endpoint);
        }
        Self {
            client: Client::from_conf(config.build()),
            bucket: settings.bucket,
        }
    }

    /// Creates or replaces a file.
    pub async fn put(
        &self,
        key: &str,
        content_type: &str,
        body: impl Into<ByteStream>,
    ) -> Result<(), S3Error> {
        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .content_type(content_type)
            .body(body.into())
            .send()
            .await
            .map(|_| ())
            .map_err(failed)
    }

    /// `None` when there is no such file. `.collect().await` reads the whole file into memory.
    pub async fn get(&self, key: &str) -> Result<Option<ByteStream>, S3Error> {
        let result = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await;
        match result {
            Ok(object) => Ok(Some(object.body)),
            Err(error)
                if error
                    .as_service_error()
                    .is_some_and(|error| error.is_no_such_key()) =>
            {
                Ok(None)
            }
            Err(error) => Err(failed(error)),
        }
    }

    /// Succeeds when there is no such file.
    pub async fn delete(&self, key: &str) -> Result<(), S3Error> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map(|_| ())
            .map_err(failed)
    }

    /// A URL that accepts one `PUT` of exactly `size` bytes with this `Content-Type`.
    /// Check both against your own limits first.
    pub async fn upload_url(
        &self,
        key: &str,
        content_type: &str,
        size: i64,
        valid_for: Duration,
    ) -> Result<String, S3Error> {
        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .content_type(content_type)
            .content_length(size)
            .presigned(PresigningConfig::expires_in(valid_for).map_err(failed)?)
            .await
            .map(|request| request.uri().to_owned())
            .map_err(failed)
    }

    /// A URL that anyone can read the file from until it expires.
    pub async fn download_url(&self, key: &str, valid_for: Duration) -> Result<String, S3Error> {
        self.client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .presigned(PresigningConfig::expires_in(valid_for).map_err(failed)?)
            .await
            .map(|request| request.uri().to_owned())
            .map_err(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    fn settings() -> Settings {
        Settings {
            bucket: "files".into(),
            region: "us-east-1".into(),
            access_key_id: "id".into(),
            secret_access_key: "very-secret".into(),
            endpoint: Some("http://127.0.0.1:9000".into()),
            path_style: true,
        }
    }

    #[tokio::test]
    async fn signed_urls_carry_the_limits_and_not_the_secret() {
        let s3 = S3::new(settings());
        let upload = s3
            .upload_url("a b.png", "image/png", 5, MINUTE)
            .await
            .unwrap();
        assert!(
            upload.starts_with("http://127.0.0.1:9000/files/a%20b.png?"),
            "{upload}"
        );
        assert!(upload.contains("X-Amz-Expires=60"), "{upload}");
        assert!(
            upload.contains("X-Amz-SignedHeaders=content-length%3Bcontent-type%3Bhost"),
            "{upload}"
        );
        let download = s3.download_url("a b.png", MINUTE).await.unwrap();
        for url in [upload, download] {
            assert!(url.contains("X-Amz-Signature=") && !url.contains("very-secret"));
        }
    }

    #[tokio::test]
    async fn the_bucket_becomes_a_subdomain_without_path_style() {
        let s3 = S3::new(Settings {
            endpoint: None,
            path_style: false,
            ..settings()
        });
        let url = s3.download_url("a.png", MINUTE).await.unwrap();
        assert!(
            url.starts_with("https://files.s3.us-east-1.amazonaws.com/a.png?"),
            "{url}"
        );
    }

    #[tokio::test]
    #[ignore = "writes to the bucket in the S3_* variables"]
    async fn files_round_trip() {
        let s3 = S3::from_env().unwrap();
        let key = format!("salvo-s3-test/{}", std::process::id());
        assert!(s3.get(&key).await.unwrap().is_none());
        s3.put(&key, "text/plain", b"hello".to_vec()).await.unwrap();
        let body = s3.get(&key).await.unwrap().unwrap();
        assert_eq!(body.collect().await.unwrap().to_vec(), b"hello");
        s3.delete(&key).await.unwrap();
        assert!(s3.get(&key).await.unwrap().is_none());
    }
}
