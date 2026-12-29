// SPDX-FileCopyrightText: Copyright (c) 2026 Yunova Co., Ltd. All rights reserved.
// SPDX-License-Identifier: MIT
//! Complete, finite BootOptions reads for BMCs without collection expansion.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::time::Duration;

use reqwest::StatusCode;
use serde_json::Value;

use crate::model::BootOption;
use crate::{Collection, RedfishError};

type Body = HashMap<String, Value>;
const MAX_BOOT_OPTIONS: usize = 64;
const FALLBACK_DEADLINE: Duration = Duration::from_secs(90);

fn invalid(reason: &str) -> RedfishError {
    RedfishError::GenericError {
        error: format!("Incomplete or unsafe BootOptions fallback: {reason}"),
    }
}

// The caller supplies its selected system's exact collection. Other
// collections and all errors except HTTP501 keep their existing behavior.
pub(crate) async fn read<F, Fut>(
    collection_url: String,
    selected_boot_options: &str,
    fetch: F,
) -> Result<Collection, RedfishError>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<Body, RedfishError>>,
{
    read_with_deadline(
        collection_url,
        selected_boot_options,
        fetch,
        FALLBACK_DEADLINE,
    )
    .await
}

async fn read_with_deadline<F, Fut>(
    collection_url: String,
    selected_boot_options: &str,
    mut fetch: F,
    deadline: Duration,
) -> Result<Collection, RedfishError>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<Body, RedfishError>>,
{
    let expanded = format!("{collection_url}?$expand=.($levels=1)");
    match fetch(expanded.clone()).await {
        Ok(body) => {
            return Ok(Collection {
                url: expanded,
                body,
            })
        }
        Err(RedfishError::HTTPErrorCode { status_code, .. })
            if status_code == StatusCode::NOT_IMPLEMENTED
                && collection_url == selected_boot_options => {}
        Err(error) => return Err(error),
    }

    tokio::time::timeout(deadline, async {
        let mut body = fetch(collection_url.clone()).await?;
        let canonical = format!("/redfish/v1/{collection_url}");
        if body.get("@odata.id").and_then(Value::as_str) != Some(canonical.as_str())
            || body.get("@odata.type").and_then(Value::as_str)
                != Some("#BootOptionCollection.BootOptionCollection")
            || body.contains_key("Members@odata.nextLink")
        {
            return Err(invalid("collection identity/type or pagination"));
        }
        let members = body
            .get("Members")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("missing member array"))?;
        let count = body
            .get("Members@odata.count")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("missing member count"))?;
        if members.len() > MAX_BOOT_OPTIONS || count != members.len() as u64 {
            return Err(invalid("member count mismatch or limit"));
        }

        let prefix = format!("{canonical}/");
        let mut unique = HashSet::new();
        let mut links = Vec::with_capacity(members.len());
        // Validate the entire navigation list before the first member GET.
        for member in members {
            let uri = member
                .get("@odata.id")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("missing member URI"))?;
            let name = uri
                .strip_prefix(&prefix)
                .ok_or_else(|| invalid("member outside the exact collection"))?;
            if name.is_empty()
                || name.len() > 64
                || matches!(name, "." | "..")
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
                || !unique.insert(uri)
            {
                return Err(invalid("invalid or duplicate member URI"));
            }
            links.push((uri.to_string(), name.to_string()));
        }

        let mut complete = Vec::with_capacity(links.len());
        let mut references = HashSet::new();
        for (uri, name) in links {
            // Every URI has already passed the exact local collection prefix.
            let relative = uri
                .strip_prefix("/redfish/v1/")
                .ok_or_else(|| invalid("member has no local Redfish prefix"))?;
            let member = fetch(relative.to_string()).await?;
            let value = Value::Object(member.into_iter().collect());
            if value.get("@odata.id").and_then(Value::as_str) != Some(uri.as_str())
                || !value
                    .get("@odata.type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.starts_with("#BootOption.") && t.ends_with(".BootOption"))
            {
                return Err(invalid("member identity/type mismatch"));
            }
            let option: BootOption = serde_json::from_value(value.clone())
                .map_err(|_| invalid("member cannot deserialize completely"))?;
            if option.id != name
                || option.name.is_empty()
                || option.display_name.is_empty()
                || option.boot_option_reference.is_empty()
                || !references.insert(option.boot_option_reference)
            {
                return Err(invalid("missing or duplicate boot identity"));
            }
            complete.push(value);
        }
        // A failed member never returns a partial/empty replacement collection.
        body.insert("Members".into(), Value::Array(complete));
        Ok(Collection {
            url: collection_url.clone(),
            body,
        })
    })
    .await
    .map_err(|_| invalid("aggregate read deadline exceeded"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::future::ready;

    const URL: &str = "Systems/fixture/BootOptions";

    fn map(value: Value) -> Body {
        serde_json::from_value(value).unwrap()
    }

    fn collection(names: &[&str]) -> Body {
        map(json!({
            "@odata.id": format!("/redfish/v1/{URL}"),
            "@odata.type": "#BootOptionCollection.BootOptionCollection",
            "Name": "BootOptions",
            "Members@odata.count": names.len(),
            "Members": names.iter().map(|name| json!({"@odata.id":format!("/redfish/v1/{URL}/{name}")})).collect::<Vec<_>>()
        }))
    }

    fn member(name: &str) -> Body {
        map(json!({
            "@odata.id": format!("/redfish/v1/{URL}/{name}"),
            "@odata.type": "#BootOption.v1_0_3.BootOption",
            "Id": name, "Name": name, "DisplayName": "HTTP IPv4 fixture",
            "BootOptionReference": name, "BootOptionEnabled": true
        }))
    }

    fn status(code: StatusCode) -> Result<Body, RedfishError> {
        Err(RedfishError::HTTPErrorCode {
            url: "https://fixture.invalid/redfish/v1/".into(),
            status_code: code,
            response_body: "disposable fixture".into(),
        })
    }

    async fn run(
        url: &str,
        responses: Vec<Result<Body, RedfishError>>,
    ) -> (Result<Collection, RedfishError>, Vec<String>) {
        let mut seen = Vec::new();
        let mut responses = responses.into_iter();
        let result = read(url.into(), URL, |url| {
            seen.push(url);
            ready(responses.next().expect("unplanned read"))
        })
        .await;
        assert!(responses.next().is_none(), "planned read was skipped");
        (result, seen)
    }

    #[tokio::test]
    async fn supported_expansion_keeps_one_request() {
        let body = collection(&[]);
        let (out, seen) = run(URL, vec![Ok(body.clone())]).await;
        assert_eq!(out.unwrap().body, body);
        assert_eq!(seen, [format!("{URL}?$expand=.($levels=1)")]);
    }

    #[tokio::test]
    async fn unsupported_expansion_reads_every_member_in_order() {
        let (out, seen) = run(
            URL,
            vec![
                status(StatusCode::NOT_IMPLEMENTED),
                Ok(collection(&["Boot0001", "Boot0002"])),
                Ok(member("Boot0001")),
                Ok(member("Boot0002")),
            ],
        )
        .await;
        let parsed = out.unwrap().try_get::<BootOption>().unwrap();
        assert_eq!(parsed.members.len(), 2);
        assert_eq!(parsed.failed_to_deserialize_count, 0);
        assert_eq!(parsed.members[1].boot_option_reference, "Boot0002");
        assert_eq!(
            seen,
            [
                format!("{URL}?$expand=.($levels=1)"),
                URL.into(),
                format!("{URL}/Boot0001"),
                format!("{URL}/Boot0002")
            ]
        );
    }

    #[tokio::test]
    async fn auth_network_and_other_status_errors_do_not_fallback() {
        for code in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::BAD_REQUEST,
            StatusCode::NOT_FOUND,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            let (out, seen) = run(URL, vec![status(code)]).await;
            assert!(
                matches!(out, Err(RedfishError::HTTPErrorCode {status_code,..})if status_code==code)
            );
            assert_eq!(seen.len(), 1);
        }
        let (out, seen) = run(URL, vec![Err(RedfishError::NoContent)]).await;
        assert!(matches!(out, Err(RedfishError::NoContent)));
        assert_eq!(seen.len(), 1);
        let source = reqwest::Client::new().get("http://[").build().unwrap_err();
        let (out, seen) = run(
            URL,
            vec![Err(RedfishError::NetworkError {
                url: "https://fixture.invalid/".into(),
                source,
            })],
        )
        .await;
        assert!(matches!(out, Err(RedfishError::NetworkError { .. })));
        assert_eq!(seen.len(), 1);
    }

    #[tokio::test]
    async fn other_systems_and_collections_do_not_fallback() {
        for url in [
            "AccountService/Accounts",
            "Systems/other/BootOptions",
            "Systems/fixture/BootOptions/",
        ] {
            let (out, seen) = run(url, vec![status(StatusCode::NOT_IMPLEMENTED)]).await;
            assert!(out.is_err());
            assert_eq!(seen.len(), 1);
        }
    }

    #[tokio::test]
    async fn unsafe_links_are_all_rejected_before_any_member_read() {
        for bad in [
            "https://foreign.invalid/redfish/v1/Systems/fixture/BootOptions/Boot0002",
            "/redfish/v1/Systems/other/BootOptions/Boot0002",
            "/redfish/v1/Systems/fixture/BootOptionsOther/Boot0002",
            "/redfish/v1/Systems/fixture/BootOptions/../Accounts",
            "/redfish/v1/Systems/fixture/BootOptions/%2e%2e",
            "/redfish/v1/Systems/fixture/BootOptions/Boot0002?x=1",
            "/redfish/v1/Systems/fixture/BootOptions/Boot0001",
        ] {
            let mut body = collection(&["Boot0001", "Boot0002"]);
            body.get_mut("Members").unwrap()[1] = json!({"@odata.id":bad});
            let (out, seen) = run(URL, vec![status(StatusCode::NOT_IMPLEMENTED), Ok(body)]).await;
            assert!(out.is_err());
            assert_eq!(seen.len(), 2);
        }
    }

    #[tokio::test]
    async fn incomplete_paginated_and_oversized_collections_do_not_read_members() {
        let mut variants = Vec::new();
        let mut wrong = collection(&["Boot0001"]);
        wrong.insert("Members@odata.count".into(), json!(2));
        variants.push(wrong);
        let mut missing = collection(&[]);
        missing.remove("Members");
        variants.push(missing);
        let mut paged = collection(&[]);
        paged.insert("Members@odata.nextLink".into(), json!("next"));
        variants.push(paged);
        let mut foreign = collection(&[]);
        foreign.insert(
            "@odata.id".into(),
            json!("/redfish/v1/Systems/other/BootOptions"),
        );
        variants.push(foreign);
        let names: Vec<_> = (0..65).map(|i| format!("Boot{i:04}")).collect();
        variants.push(collection(
            &names.iter().map(String::as_str).collect::<Vec<_>>(),
        ));
        for body in variants {
            let (out, seen) = run(URL, vec![status(StatusCode::NOT_IMPLEMENTED), Ok(body)]).await;
            assert!(out.is_err());
            assert_eq!(seen.len(), 2);
        }
    }

    #[tokio::test]
    async fn missing_member_error_never_returns_partial_collection() {
        let (out, seen) = run(
            URL,
            vec![
                status(StatusCode::NOT_IMPLEMENTED),
                Ok(collection(&["Boot0001", "Boot0002"])),
                Ok(member("Boot0001")),
                status(StatusCode::NOT_FOUND),
            ],
        )
        .await;
        assert!(matches!(
            out,
            Err(RedfishError::HTTPErrorCode {
                status_code: StatusCode::NOT_FOUND,
                ..
            })
        ));
        assert_eq!(seen.len(), 4);
    }

    #[tokio::test]
    async fn incomplete_foreign_and_duplicate_member_payloads_fail() {
        let mut variants = Vec::new();
        let mut missing = member("Boot0002");
        missing.remove("DisplayName");
        variants.push(missing);
        let mut foreign = member("Boot0002");
        foreign.insert(
            "@odata.id".into(),
            json!("/redfish/v1/Systems/other/BootOptions/Boot0002"),
        );
        variants.push(foreign);
        let mut duplicate = member("Boot0002");
        duplicate.insert("BootOptionReference".into(), json!("Boot0001"));
        variants.push(duplicate);
        let mut wrong_id = member("Boot0002");
        wrong_id.insert("Id".into(), json!("Boot0003"));
        variants.push(wrong_id);
        for body in variants {
            let (out, seen) = run(
                URL,
                vec![
                    status(StatusCode::NOT_IMPLEMENTED),
                    Ok(collection(&["Boot0001", "Boot0002"])),
                    Ok(member("Boot0001")),
                    Ok(body),
                ],
            )
            .await;
            assert!(out.is_err());
            assert_eq!(seen.len(), 4);
        }
    }

    #[tokio::test]
    async fn sixty_four_members_are_supported_without_parallel_reads() {
        let names: Vec<_> = (0..64).map(|i| format!("Boot{i:04}")).collect();
        let mut responses = vec![
            status(StatusCode::NOT_IMPLEMENTED),
            Ok(collection(
                &names.iter().map(String::as_str).collect::<Vec<_>>(),
            )),
        ];
        responses.extend(names.iter().map(|name| Ok(member(name))));
        let (out, seen) = run(URL, responses).await;
        assert_eq!(
            out.unwrap().try_get::<BootOption>().unwrap().members.len(),
            64
        );
        assert_eq!(seen.len(), 66);
    }

    #[tokio::test]
    async fn stalled_member_hits_the_aggregate_deadline_without_partial_result() {
        let mut calls = 0;
        let result = read_with_deadline(
            URL.into(),
            URL,
            |_| {
                calls += 1;
                let n = calls;
                async move {
                    match n {
                        1 => status(StatusCode::NOT_IMPLEMENTED),
                        2 => Ok(collection(&["Boot0001", "Boot0002"])),
                        3 => Ok(member("Boot0001")),
                        4 => std::future::pending::<Result<Body, RedfishError>>().await,
                        _ => panic!("unexpected retry"),
                    }
                }
            },
            Duration::from_millis(50),
        )
        .await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("aggregate read deadline"));
        assert_eq!(calls, 4);
    }
}
