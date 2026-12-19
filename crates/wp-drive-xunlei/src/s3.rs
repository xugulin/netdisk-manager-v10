//! 迅雷上传返回的 S3 兼容对象存储：最小 AWS SigV4 + 单 PUT / 分片上传。
//!
//! 迅雷 `POST /drive/v1/files` 的 `UPLOAD_TYPE_RESUMABLE` 响应会给一组临时
//! `access_key_id/access_key_secret/security_token/bucket/endpoint/key`；
//! region 固定 `xunlei`，service 为 `s3`。这里不引入 AWS SDK，按 SigV4 规范手写。

use crate::XunleiDrive;
use hmac::{Hmac, Mac};
use reqwest::{Client, Method};
use sha2::{Digest, Sha256};
use wp_core::model::ProgressFn;
use wp_core::{Error, Result};

#[derive(Debug, Clone)]
pub(crate) struct S3Params {
    pub endpoint: String,
    pub bucket: String,
    pub key: String,
    pub access_key_id: String,
    pub access_key_secret: String,
    pub security_token: String,
}

struct SignedCfg {
    base: String,
    host: String,
    access_key: String,
    secret_key: String,
    security_token: String,
    key_uri: String,
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hmac_sha256(key: &[u8], data: &str) -> Vec<u8> {
    type HmacSha256 = Hmac<Sha256>;
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC key");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// AWS SigV4 要求的 URI 编码：不保留 `+`/`*`/`%2F` 等差异。
fn uri_encode(s: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && b == b'/');
        if keep {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn canonical_query(pairs: &[(String, String)]) -> String {
    let mut encoded: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (uri_encode(k, true), uri_encode(v, true)))
        .collect();
    encoded.sort();
    encoded
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn normalize_endpoint(endpoint: &str, bucket: &str) -> (String, String) {
    let ep = endpoint.trim().trim_end_matches('/');
    let ep = ep
        .strip_prefix("https://")
        .or_else(|| ep.strip_prefix("http://"))
        .unwrap_or(ep)
        .trim_end_matches('/');
    let host = if ep.starts_with(&format!("{bucket}.")) {
        ep.to_string()
    } else {
        format!("{bucket}.{ep}")
    };
    (format!("https://{host}"), host)
}

fn signing_key(secret: &str, date: &str) -> Vec<u8> {
    let k_date = hmac_sha256(format!("AWS4{secret}").as_bytes(), date);
    let k_region = hmac_sha256(&k_date, "xunlei");
    let k_service = hmac_sha256(&k_region, "s3");
    hmac_sha256(&k_service, "aws4_request")
}

/// 返回额外请求头（Authorization / x-amz-*）；调用方已带 payload 的 sha256。
fn sign_headers(
    cfg: &SignedCfg,
    method: &str,
    uri: &str,
    query: &str,
    payload_hash: &str,
) -> Vec<(String, String)> {
    let now = chrono::Utc::now();
    let date = now.format("%Y%m%d").to_string();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let mut headers: Vec<(String, String)> = vec![
        ("host".to_string(), cfg.host.clone()),
        ("x-amz-content-sha256".to_string(), payload_hash.to_string()),
        ("x-amz-date".to_string(), amz_date.clone()),
    ];
    if !cfg.security_token.trim().is_empty() {
        headers.push((
            "x-amz-security-token".to_string(),
            cfg.security_token.trim().to_string(),
        ));
    }
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    let canonical_headers: String = headers
        .iter()
        .map(|(k, v)| format!("{k}:{}\n", v.trim()))
        .collect();
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_request = format!(
        "{method}\n{uri}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let scope = format!("{date}/xunlei/s3/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let signature = hex(&hmac_sha256(&signing_key(&cfg.secret_key, &date), &string_to_sign));
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        cfg.access_key
    );
    let mut out = vec![
        ("Authorization".to_string(), auth),
        ("x-amz-date".to_string(), amz_date),
        ("x-amz-content-sha256".to_string(), payload_hash.to_string()),
    ];
    if !cfg.security_token.trim().is_empty() {
        out.push((
            "x-amz-security-token".to_string(),
            cfg.security_token.trim().to_string(),
        ));
    }
    out
}

async fn send_signed(
    client: &Client,
    cfg: &SignedCfg,
    method: Method,
    uri: &str,
    query: &[(String, String)],
    body: Vec<u8>,
    content_type: Option<&str>,
) -> Result<reqwest::Response> {
    let qs = canonical_query(query);
    let url = format!(
        "{}{}{}",
        cfg.base,
        uri,
        if qs.is_empty() {
            String::new()
        } else {
            format!("?{qs}")
        }
    );
    let payload_hash = sha256_hex(&body);
    let headers = sign_headers(cfg, method.as_str(), uri, &qs, &payload_hash);
    let mut req = client.request(method, &url);
    for (k, v) in &headers {
        req = req.header(k, v);
    }
    if let Some(ct) = content_type {
        req = req.header(reqwest::header::CONTENT_TYPE, ct);
    }
    if !body.is_empty() {
        req = req.body(body);
    }
    req.send()
        .await
        .map_err(|e| Error::network(format!("迅雷对象存储上传请求失败：{e}")))
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_string())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

async fn read_resp(resp: reqwest::Response, what: &str) -> Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let text = resp.text().await.unwrap_or_default();
    Err(Error::server(
        status.as_u16() as i64,
        format!("迅雷对象存储{what}失败（HTTP {}）：{}", status.as_u16(), crate::api::snippet(&text, 400)),
    ))
}

async fn abort_upload(client: &Client, cfg: &SignedCfg, upload_id: &str) {
    let _ = send_signed(
        client,
        cfg,
        Method::DELETE,
        &cfg.key_uri,
        &[("uploadId".to_string(), upload_id.to_string())],
        Vec::new(),
        None,
    )
    .await;
}

/// 上传对象：小文件单 PUT，大文件 S3 分片。`size` 是本地文件字节数。
pub(crate) async fn upload_file(
    drive: &XunleiDrive,
    params: &S3Params,
    local: &std::path::Path,
    size: u64,
    part_size: u64,
    progress: &mut ProgressFn,
) -> Result<()> {
    let (base, host) = normalize_endpoint(&params.endpoint, &params.bucket);
    let key = params.key.trim_start_matches('/').to_string();
    let cfg = SignedCfg {
        base,
        host,
        access_key: params.access_key_id.clone(),
        secret_key: params.access_key_secret.clone(),
        security_token: params.security_token.clone(),
        key_uri: format!("/{}", uri_encode(&key, false)),
    };
    let client = &drive.http;
    if size <= part_size {
        let data = tokio::fs::read(local).await?;
        let resp = send_signed(
            client,
            &cfg,
            Method::PUT,
            &cfg.key_uri,
            &[],
            data,
            None,
        )
        .await?;
        let _ = read_resp(resp, "上传").await?;
        let _ = progress(size, size);
        return Ok(());
    }
    // 1) 初始化分片
    let resp = send_signed(
        client,
        &cfg,
        Method::POST,
        &cfg.key_uri,
        &[("uploads".to_string(), String::new())],
        Vec::new(),
        None,
    )
    .await?;
    let resp = read_resp(resp, "初始化分片上传").await?;
    let text = resp.text().await.unwrap_or_default();
    let upload_id = xml_tag(&text, "UploadId")
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            Error::server(
                0,
                format!(
                    "迅雷对象存储未返回 UploadId：{}",
                    crate::api::snippet(&text, 300)
                ),
            )
        })?;
    let mut file = tokio::fs::File::open(local).await?;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let num_parts = (size + part_size - 1) / part_size;
    let mut parts: Vec<(u32, String)> = Vec::new();
    let mut done = 0u64;
    let mut buf = vec![0u8; part_size as usize];
    for part in 1..=num_parts {
        let n = std::cmp::min(part_size, size - done) as usize;
        file.seek(std::io::SeekFrom::Start(done)).await?;
        file.read_exact(&mut buf[..n]).await?;
        let body = buf[..n].to_vec();
        let resp = send_signed(
            client,
            &cfg,
            Method::PUT,
            &cfg.key_uri,
            &[
                ("partNumber".to_string(), part.to_string()),
                ("uploadId".to_string(), upload_id.clone()),
            ],
            body,
            None,
        )
        .await;
        let resp = match resp {
            Ok(r) => read_resp(r, &format!("上传分片 {part}/{num_parts}")).await,
            Err(e) => Err(e),
        };
        let resp = match resp {
            Ok(r) => r,
            Err(e) => {
                abort_upload(client, &cfg, &upload_id).await;
                return Err(e);
            }
        };
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_string();
        let etag = if etag.is_empty() {
            // 少数兼容实现只在 XML 里返回 ETag；再试响应体。
            let text = resp.text().await.unwrap_or_default();
            let body_etag = xml_tag(&text, "ETag").unwrap_or_default();
            if body_etag.is_empty() {
                abort_upload(client, &cfg, &upload_id).await;
                return Err(Error::server(
                    0,
                    format!("迅雷对象存储分片 {part} 未返回 ETag"),
                ));
            }
            body_etag
        } else {
            etag
        };
        let etag = if etag.starts_with('"') {
            etag
        } else {
            format!("\"{etag}\"")
        };
        parts.push((part as u32, etag));
        done += n as u64;
        if !progress(done, size) {
            abort_upload(client, &cfg, &upload_id).await;
            return Err(Error::Canceled("上传已取消".into()));
        }
    }
    // 2) 完成分片
    let mut xml = String::from("<CompleteMultipartUpload>");
    for (n, etag) in &parts {
        xml.push_str(&format!(
            "<Part><PartNumber>{n}</PartNumber><ETag>{}</ETag></Part>",
            xml_escape(etag)
        ));
    }
    xml.push_str("</CompleteMultipartUpload>");
    let resp = send_signed(
        client,
        &cfg,
        Method::POST,
        &cfg.key_uri,
        &[("uploadId".to_string(), upload_id.clone())],
        xml.into_bytes(),
        Some("application/xml"),
    )
    .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            abort_upload(client, &cfg, &upload_id).await;
            return Err(e);
        }
    };
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() || text.contains("<Error>") {
        abort_upload(client, &cfg, &upload_id).await;
        return Err(Error::server(
            status.as_u16() as i64,
            format!(
                "迅雷对象存储完成分片失败（HTTP {}）：{}",
                status.as_u16(),
                crate::api::snippet(&text, 400)
            ),
        ));
    }
    let _ = progress(size, size);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sigv4_known_vector() {
        // AWS SigV4 官方示例（GET Object，examplebucket，20130524T000000Z）。
        // 我们的 sign_headers 使用当前时间，这里只校验稳定部分：规范化 URI/查询、签名密钥。
        assert_eq!(
            uri_encode("test$file.text", false),
            "test%24file.text"
        );
        assert_eq!(
            canonical_query(&[
                ("partNumber".into(), "2".into()),
                ("uploadId".into(), "abc".into())
            ]),
            "partNumber=2&uploadId=abc"
        );
        let key = signing_key("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", "20130524");
        assert_eq!(
            hex(&key),
            "15aa1ef910592db8372b6a158d4e9650f0ec5b1c70d257cc3684bb7ac1552681"
        );
    }

    #[test]
    fn endpoint_host() {
        let (base, host) = normalize_endpoint("bucket.s3.example.com", "bucket");
        assert_eq!(base, "https://bucket.s3.example.com");
        assert_eq!(host, "bucket.s3.example.com");
        let (base, host) = normalize_endpoint("https://s3.example.com", "bucket");
        assert_eq!(base, "https://bucket.s3.example.com");
        assert_eq!(host, "bucket.s3.example.com");
        assert_eq!(uri_encode("a b/中文.txt", false), "a%20b/%E4%B8%AD%E6%96%87.txt");
    }

    #[test]
    fn xml_tag_parsing() {
        let xml = "<InitiateMultipartUploadResult><UploadId>abc123</UploadId></InitiateMultipartUploadResult>";
        assert_eq!(xml_tag(xml, "UploadId").as_deref(), Some("abc123"));
    }
}
