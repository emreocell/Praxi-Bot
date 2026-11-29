//! Resolve `bot <name-or-id>` arguments against the daemon's bot list.

use reqwest::Method;

use crate::Result;
use crate::client::{Client, exit, fail};

/// `--bot <name-or-id>`: accept a UUID as is, else the one bot with that exact name.
pub(crate) async fn resolve_bot(c: &Client, wanted: &str) -> Result<String> {
    if uuid::Uuid::parse_str(wanted).is_ok() {
        let bots = c.request(Method::GET, "/v1/bots", None).await?;
        let list = bots.as_array().cloned().unwrap_or_default();
        if list.iter().any(|b| b["id"].as_str() == Some(wanted)) {
            return Ok(wanted.to_owned());
        }
        return Err(fail(
            exit::NOT_FOUND,
            format!("no bot with id {wanted:?} (see `bot bots list`)"),
        ));
    }
    let bots = c.request(Method::GET, "/v1/bots", None).await?;
    let list = bots.as_array().cloned().unwrap_or_default();
    let named: Vec<&serde_json::Value> = list
        .iter()
        .filter(|b| b["name"].as_str().is_some_and(|n| n == wanted))
        .collect();
    match named.as_slice() {
        [one] => Ok(one["id"].as_str().unwrap_or_default().to_owned()),
        [] => Err(fail(
            exit::NOT_FOUND,
            format!("no bot named {wanted:?} (see `bot bots list`)"),
        )),
        _ => Err(fail(
            exit::REJECTED,
            format!("several bots are named {wanted:?}; use the id from `bot bots list`"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn client(url: &str) -> Client {
        Client::new(
            url,
            "abcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcdefabcd".into(),
        )
    }

    #[tokio::test]
    async fn accepts_uuid_and_resolves_exact_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/bots"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "name": "Atlas"},
                {"id": "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", "name": "Atlas"},
            ])))
            .mount(&server)
            .await;
        let c = client(&server.uri());
        assert_eq!(
            resolve_bot(&c, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")
                .await
                .unwrap(),
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
        );
        let err = resolve_bot(&c, "Atlas").await.unwrap_err().to_string();
        assert!(err.contains("several bots"), "{err}");
    }

    #[tokio::test]
    async fn name_match_is_case_sensitive() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/bots"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "name": "Scout"},
            ])))
            .mount(&server)
            .await;
        let c = client(&server.uri());
        assert_eq!(
            resolve_bot(&c, "Scout").await.unwrap(),
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
        );
        let err = resolve_bot(&c, "scout").await.unwrap_err().to_string();
        assert!(err.contains("no bot named"), "{err}");
    }
}
