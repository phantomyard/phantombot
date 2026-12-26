//! The query embedding (src/lib/openaiCompatibleEmbed.ts, geminiEmbed.ts):
//! the same request, the same checks on the answer.
//!
//! A failure comes back as TypeScript's error text, and `memory search` then
//! says so and searches without vectors. Proxy variables (`HTTP_PROXY`,
//! `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`) are followed, as every other request
//! of the engine does.

use super::config::Embeddings;
use std::time::Duration;

/// The request `resolveEmbedders(config).query` makes for `query`.
pub struct Request {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: String,
    gemini: bool,
    dims: i64,
}

pub fn request(e: &Embeddings, query: &str) -> Option<Request> {
    request_with(e, false, query)
}

/// The request `resolveEmbedders(config).document` makes for `text`: the
/// same as the query one except the search's own prefix (`document_prefix`).
pub fn request_document(e: &Embeddings, text: &str) -> Option<Request> {
    request_with(e, true, text)
}

fn request_with(e: &Embeddings, document: bool, query: &str) -> Option<Request> {
    match e {
        Embeddings::None => None,
        Embeddings::OpenAi {
            base_url,
            model,
            api_key,
            dims,
            query_prefix,
            document_prefix,
            ..
        } => {
            let query_prefix = if document {
                document_prefix
            } else {
                query_prefix
            };
            let base = crate::js::trim(base_url).trim_end_matches('/');
            if base.is_empty() {
                return None;
            }
            let mut headers = vec![("content-type", "application/json".to_string())];
            let key = crate::js::trim(api_key);
            if !key.is_empty() {
                headers.push(("authorization", format!("Bearer {key}")));
            }
            let body = serde_json::json!({
                "model": model,
                "input": format!("{query_prefix}{query}"),
                "encoding_format": "float",
            });
            Some(Request {
                url: format!("{base}/embeddings"),
                headers,
                body: serialize(&body, &["model", "input", "encoding_format"])?,
                gemini: false,
                dims: *dims,
            })
        }
        Embeddings::Gemini {
            api_key,
            model,
            dims,
        } => {
            let body = format!(
                "{{\"model\":{},\"content\":{{\"parts\":[{{\"text\":{}}}]}},\"outputDimensionality\":{dims}}}",
                serde_json::to_string(&format!("models/{model}")).ok()?,
                serde_json::to_string(query).ok()?,
            );
            Some(Request {
                url: format!(
                    "https://generativelanguage.googleapis.com/v1beta/models/{}:embedContent?key={}",
                    encode_uri_component(model),
                    encode_uri_component(api_key)
                ),
                headers: vec![("content-type", "application/json".to_string())],
                body,
                gemini: true,
                dims: *dims,
            })
        }
    }
}

/// A flat object in the given key order (serde_json's map sorts keys).
fn serialize(v: &serde_json::Value, order: &[&str]) -> Option<String> {
    let o = v.as_object()?;
    let parts: Vec<String> = order
        .iter()
        .map(|k| {
            Some(format!(
                "{}:{}",
                serde_json::to_string(k).ok()?,
                serde_json::to_string(o.get(*k)?).ok()?
            ))
        })
        .collect::<Option<_>>()?;
    Some(format!("{{{}}}", parts.join(",")))
}

/// `encodeURIComponent`.
pub(crate) fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// POST a document (or query) request and answer TypeScript's `EmbedResult`
/// as a plain result: the same error text on the same failures, so
/// `isContentRejection` (turnIndexer.ts) reads our failures as it reads
/// TypeScript's.
pub fn embed_text(e: &Embeddings, document: bool, text: &str) -> Result<Vec<f32>, String> {
    let req = if document {
        request_document(e, text)
    } else {
        request(e, text)
    };
    let req = match req {
        Some(r) => r,
        None => return Err("no embedding provider configured".into()),
    };
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => return Err(format!("network: {e}")),
    };
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| format!("network: {e}"))?;
        let mut rb = client.post(&req.url).body(req.body.clone());
        for (k, v) in &req.headers {
            rb = rb.header(*k, v);
        }
        let res = rb.send().await.map_err(|e| format!("network: {e}"))?;
        let status = res.status().as_u16();
        let bytes = res.bytes().await.map_err(|e| format!("network: {e}"))?;
        read_answer(&req, status, &bytes)
    })
}

/// `geminiEmbed` / `openaiCompatibleEmbed` error text for a response that
/// did not give a usable vector.
fn read_answer(req: &Request, status: u16, body: &[u8]) -> Result<Vec<f32>, String> {
    let v: serde_json::Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => return Err(format!("non-JSON response (HTTP {status})")),
    };
    if !(200..300).contains(&status) {
        let message = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .filter(|m| !m.is_empty());
        return Err(message
            .map(|m| m.to_string())
            .unwrap_or_else(|| format!("HTTP {status}")));
    }
    let values = if req.gemini {
        v.get("embedding")
            .and_then(|e| e.get("values"))
            .and_then(|x| x.as_array())
    } else {
        v.get("data")
            .and_then(|d| d.as_array())
            .and_then(|d| d.first())
            .and_then(|d| d.get("embedding"))
            .and_then(|x| x.as_array())
    };
    let values = match values {
        Some(values) if !values.is_empty() => values,
        _ => {
            return Err(if req.gemini {
                "no embedding values in response".into()
            } else {
                "no embedding in response data[0]".into()
            })
        }
    };
    let mut out = Vec::with_capacity(values.len());
    for x in values {
        let f = match x.as_f64() {
            Some(f) => f,
            None => return Err("non-numeric value in embedding".into()),
        };
        let g = f as f32;
        if !f.is_finite() {
            return Err("non-numeric value in embedding".into());
        }
        if !g.is_finite() {
            return Err("embedding value overflows Float32".into());
        }
        out.push(g);
    }
    if !req.gemini && req.dims > 0 && out.len() as i64 != req.dims {
        return Err(format!(
            "embedding dimension mismatch: expected {}, got {}",
            req.dims,
            out.len()
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn openai(dims: i64) -> Embeddings {
        Embeddings::OpenAi {
            base_url: " http://h/v1// ".into(),
            model: "m".into(),
            api_key: " k ".into(),
            dims,
            query_prefix: "q: ".into(),
            document_prefix: "d: ".into(),
            max_chunk_chars: None,
        }
    }

    #[test]
    fn requests_match_typescript() {
        let r = request(&openai(2), "héllo \"x\"").unwrap();
        assert_eq!(r.url, "http://h/v1/embeddings");
        assert_eq!(
            r.body,
            r#"{"model":"m","input":"q: héllo \"x\"","encoding_format":"float"}"#
        );
        assert_eq!(r.headers[1], ("authorization", "Bearer k".to_string()));
        let g = request(
            &Embeddings::Gemini {
                api_key: "a/b c".into(),
                model: "gemini-embedding-001".into(),
                dims: 1536,
            },
            "x",
        )
        .unwrap();
        assert!(g
            .url
            .ends_with("/models/gemini-embedding-001:embedContent?key=a%2Fb%20c"));
        assert_eq!(
            g.body,
            r#"{"model":"models/gemini-embedding-001","content":{"parts":[{"text":"x"}]},"outputDimensionality":1536}"#
        );
    }

    #[test]
    fn answers_are_read_as_typescript_reads_them() {
        let r = request(&openai(2), "x").unwrap();
        let read = |status, body: &str| read_answer(&r, status, body.as_bytes());
        let fails = |status, body: &str| read(status, body).unwrap_err();
        assert_eq!(
            read(200, r#"{"data":[{"embedding":[0.5,-1]}]}"#),
            Ok(vec![0.5, -1.0])
        );
        assert_eq!(
            fails(200, r#"{"data":[{"embedding":[0.5]}]}"#),
            "embedding dimension mismatch: expected 2, got 1"
        );
        assert_eq!(
            fails(500, r#"{"data":[{"embedding":[0.5,1]}]}"#),
            "HTTP 500"
        );
        assert_eq!(
            fails(400, r#"{"error":{"message":"too long"}}"#),
            "too long"
        );
        assert_eq!(
            fails(200, r#"{"data":[{"embedding":["1",1]}]}"#),
            "non-numeric value in embedding"
        );
        assert_eq!(
            fails(200, r#"{"data":[{"embedding":[1e300,1]}]}"#),
            "embedding value overflows Float32"
        );
        assert_eq!(fails(200, "not json"), "non-JSON response (HTTP 200)");
        assert_eq!(
            fails(200, r#"{"data":[]}"#),
            "no embedding in response data[0]"
        );
    }
}
