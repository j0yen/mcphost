//! PRD-mcphost-pii-tagging-and-log-redaction-v2
//! R6 (review finding PIIR-004) -- Given an exposed tool tagged
//! `pii: ["email"]` and one untagged, When another tenant reads
//! `host.tool.spec_shared` and `host.catalog.get`, Then `pii_args` is
//! `["email"]` for the tagged tool and `[]` for the untagged one.

use crate::common;
use common::{McpClient, TestServer, extract_structured, http_kind_registry, signup};
use serde_json::json;

#[tokio::test]
async fn piir_ac12_shared_spec_exposes_pii_args() {
    let server = TestServer::start_with_kinds(http_kind_registry()).await;
    let (ns_o, key_o) = signup(&server.base_url, "piir ac12 owner").await;
    let owner = McpClient::with_bearer(&server.base_url, &key_o);
    let (ns_r, key_r) = signup(&server.base_url, "piir ac12 reader").await;
    let reader = McpClient::with_bearer(&server.base_url, &key_r);
    // A group share: a public share would need the tool's dry run to pass, and the upstream is unreachable on purpose.
    owner.tools_call("host.group.create", json!({"name": "readers"})).await.expect("group.create");
    owner.tools_call("host.group.add", json!({"name": "readers", "namespace": ns_r})).await.expect("group.add");

    for (name, pii) in [("tagged", Some(json!(["email"]))), ("plain", None)] {
        let mut args = json!({
            "name": name,
            "kind": "http",
            "spec": {"method": "POST", "url": "http://127.0.0.1:9/x", "args_schema": {"type": "object", "properties": {"email": {"type": "string"}}}},
        });
        if let Some(p) = pii {
            args["pii"] = p;
        }
        owner.tools_call("host.tool_publish", args).await.expect("publish");
        owner
            .tools_call("host.tool_share", json!({"name": name, "visibility": "group", "group": "readers", "expose_spec": true}))
            .await
            .expect("share");
    }

    for (name, want) in [("tagged", json!(["email"])), ("plain", json!([]))] {
        let shared = extract_structured(
            &reader.tools_call("host.tool_spec_shared", json!({"tool": format!("{ns_o}.{name}")})).await.expect("spec_shared"),
        );
        assert_eq!(shared["pii_args"], want, "spec_shared {name}: {shared}");
        let got = extract_structured(
            &reader.tools_call("host.catalog.get", json!({"full_name": format!("{ns_o}.{name}")})).await.expect("catalog.get"),
        );
        assert_eq!(got["pii_args"], want, "catalog.get {name}: {got}");
    }
}
