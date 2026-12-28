//! Verifies that generated documentation, published definition copies,
//! canonical schemas/OpenAPI specs, and downloadable examples stay in sync with
//! Xolotl's source code.

#[path = "common/docs_gen.rs"]
mod docs_gen;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;
use yaml_rust2::YamlLoader;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

#[test]
fn generated_docs_and_definitions_are_up_to_date() {
    let problems = docs_gen::check_all(Path::new(ROOT));
    assert!(
        problems.is_empty(),
        "Generated documentation drifted from source definitions:\n{}\nRun `scripts/docs-gen.sh` to regenerate.",
        problems.join("\n")
    );
}

#[test]
fn configuration_schema_covers_rust_config_and_env_vars() {
    let schema_raw = std::fs::read_to_string(Path::new(ROOT).join("docs/specifications/configuration.schema.v1.json")).unwrap();
    let schema: Value = serde_json::from_str(&schema_raw).unwrap();

    // Build a Config instance with every optional sub-section populated so every
    // serialized Rust field is checked against the canonical JSON Schema.
    let mut cfg = xolotl::config::Config::default();
    cfg.export.clickhouse = Some(xolotl::config::ClickHouseConfig::default());
    cfg.export.nats = Some(xolotl::config::NatsConfig::default());
    cfg.ui.oidc = Some(xolotl::config::OidcConfig {
        issuer: "https://id.example.test".into(),
        client_id: "client".into(),
        redirect_url: "https://xolotl.example.test/admin/session/callback".into(),
        admin_group: "admins".into(),
    });
    cfg.forward_proxy = Some(xolotl::config::ForwardProxyConfig {
        listen: "127.0.0.1:8318".parse().unwrap(),
        ports: vec![443],
        capture_hosts: vec![],
        tls: xolotl::config::ForwardProxyTlsConfig { cert_file: "cert.pem".into(), key_file: "key.pem".into() },
        pki: Some(xolotl::config::ForwardProxyPkiConfig { mount: "pki".into(), role: "proxy".into() }),
    });
    cfg.gateway.providers.insert(
        "sample".into(),
        xolotl::config::ProviderConfig {
            kind: xolotl::config::ProviderKind::Anthropic,
            enabled: Some(true),
            base_url: Some("https://api.anthropic.com".into()),
            secret: Some("providers/sample".into()),
            no_auth: false,
            headers: BTreeMap::new(),
            workload_identity: Some(xolotl::config::WorkloadIdentity::default()),
        },
    );
    cfg.catalog.metadata.insert("sample/model".into(), xolotl::metadata::Override::default());
    let entry = serde_json::json!({"note": "x", "match": {"artificial_analysis": "x", "openrouter": false}, "outside": true, "efforts": {"high": {"execute": "low"}}});
    cfg.catalog.trust.insert("sample/model".into(), serde_json::from_value(entry).unwrap());
    cfg.mcp.servers.insert("sample".into(), xolotl::config::McpServerConfig::default());

    let serialized = serde_json::to_value(&cfg).unwrap();
    let mut missing = Vec::new();
    check_object_keys(&serialized, &schema, "", &mut missing);
    assert!(missing.is_empty(), "Config fields missing from docs/specifications/configuration.schema.v1.json:\n{}", missing.join("\n"));

    // Verify every env("...") referenced in src/config.rs is declared in x-env.
    let config_rs = std::fs::read_to_string(Path::new(ROOT).join("src/config.rs")).unwrap();
    let mut src_envs = BTreeSet::new();
    let mut rest = config_rs.as_str();
    while let Some(pos) = rest.find("env(\"") {
        rest = &rest[pos + 5..];
        if let Some(end) = rest.find('"') {
            src_envs.insert(rest[..end].to_string());
            rest = &rest[end + 1..];
        }
    }
    let mut schema_envs = BTreeSet::new();
    for entry in schema["x-env"].as_array().into_iter().flatten() {
        if let Some(name) = entry["name"].as_str() {
            schema_envs.insert(name.to_string());
        }
        for alias in entry["aliases"].as_array().into_iter().flatten() {
            if let Some(a) = alias.as_str() {
                schema_envs.insert(a.to_string());
            }
        }
    }
    for var in &src_envs {
        assert!(schema_envs.contains(var), "src/config.rs reads env var {var}, which is missing from configuration.schema.v1.json x-env");
    }
    // src/telemetry.rs reads RUST_LOG via EnvFilter::try_from_default_env() before falling back to telemetry.log_filter.
    assert!(
        schema_envs.contains("RUST_LOG"),
        "RUST_LOG (read by src/telemetry.rs) must be documented in configuration.schema.v1.json x-env"
    );
}

fn check_object_keys(value: &Value, schema: &Value, path: &str, missing: &mut Vec<String>) {
    let Some(obj) = value.as_object() else { return };
    if let Some(props) = schema["properties"].as_object() {
        for (key, child) in obj {
            let child_path = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
            match props.get(key) {
                None => missing.push(child_path),
                Some(child_schema) => check_object_keys(child, child_schema, &child_path, missing),
            }
        }
    } else if let Some(addl) = schema.get("additionalProperties").filter(|v| v.is_object()) {
        for (key, child) in obj {
            let child_path = format!("{path}.{key}");
            check_object_keys(child, addl, &child_path, missing);
        }
    }
}

#[test]
fn openapi_spec_covers_every_server_http_route() {
    let openapi_raw = std::fs::read_to_string(Path::new(ROOT).join("docs/specifications/http-api.openapi.yml")).unwrap();
    let doc = &YamlLoader::load_from_str(&openapi_raw).unwrap()[0];
    let spec_paths: BTreeSet<String> =
        doc["paths"].as_hash().expect("openapi paths").keys().filter_map(|k| k.as_str().map(str::to_string)).collect();

    let mut code_paths = BTreeSet::new();
    code_paths.insert("/mcp".to_string());

    for (file, prefix) in [
        ("src/server/mod.rs", ""),
        ("src/server/admin.rs", "/admin"),
        ("src/server/session.rs", "/admin"),
        ("src/server/trust.rs", "/admin"),
        ("src/server/management.rs", "/v0/management"),
    ] {
        let src = std::fs::read_to_string(Path::new(ROOT).join(file)).unwrap();
        for route in extract_axum_routes(&src) {
            if prefix.is_empty() && (route == "/" || route == "/assets/{*path}") {
                continue;
            }
            let normalized = format!("{prefix}{}", route.replace("{*", "{"));
            code_paths.insert(normalized);
        }
    }

    // The handler of `/{provider}/{rest}` serves the LLM endpoints, which the
    // spec describes one by one.
    let llm = ["/v1/messages", "/v1/messages/count_tokens", "/v1/responses", "/v1/responses/compact", "/v1/chat/completions"];
    assert!(llm.iter().all(|p| xolotl::catalog::Wire::for_path(p).is_some()));
    code_paths.extend(llm.map(|p| format!("/{{provider}}{p}")));
    code_paths.extend(
        ["/codex/v1/responses", "/codex/backend-api/codex/responses", "/codex/backend-api/codex/responses/compact"].map(String::from),
    );

    let missing_in_spec: Vec<_> = code_paths.difference(&spec_paths).cloned().collect();
    let extra_in_spec: Vec<_> = spec_paths.difference(&code_paths).cloned().collect();
    assert!(
        missing_in_spec.is_empty() && extra_in_spec.is_empty(),
        "OpenAPI routes diverge from src/server/:\nmissing in spec: {missing_in_spec:?}\nextra in spec: {extra_in_spec:?}"
    );
}

/// A hold refuses a request on every endpoint that has a conversation, and on
/// no other. Its answer has other fields and headers than a pool cooling down.
#[test]
fn the_reference_names_the_refusals_of_held_conversations() {
    let openapi_raw = std::fs::read_to_string(Path::new(ROOT).join("docs/specifications/http-api.openapi.yml")).unwrap();
    let doc = &YamlLoader::load_from_str(&openapi_raw).unwrap()[0];
    let mut named = BTreeSet::new();
    for (path, item) in doc["paths"].as_hash().unwrap() {
        let path = path.as_str().unwrap();
        let limited = item["post"]["responses"]["429"]["description"].as_str().unwrap_or_default();
        if !limited.contains("on hold for a budget service") {
            continue;
        }
        named.insert(path);
        let form: &[&str] = if path.contains("/messages") {
            &["`rate_limit_error`", "at least 120"]
        } else {
            &["`usage_limit_reached` with `resets_at`", "no `Retry-After` or usage headers"]
        };
        assert!(form.iter().all(|f| limited.contains(f)), "{path}: {limited}");
    }
    let conversations = [
        "/codex/backend-api/codex/responses",
        "/codex/backend-api/codex/responses/compact",
        "/{provider}/v1/chat/completions",
        "/{provider}/v1/messages",
        "/{provider}/v1/responses",
        "/{provider}/v1/responses/compact",
    ];
    assert_eq!(named, BTreeSet::from(conversations));

    // A client can have its answer before the refusal is saved, so the list promises no more.
    let refusals = doc["components"]["schemas"]["HoldsAnswer"]["properties"]["refusals"]["description"].as_str().unwrap();
    assert!(refusals.contains("in a later list") && refusals.contains("can't be saved is in none"), "{refusals}");
}

fn extract_axum_routes(source: &str) -> Vec<String> {
    let mut routes = Vec::new();
    let mut rest = source;
    while let Some(pos) = rest.find(".route(\"") {
        rest = &rest[pos + 8..];
        if let Some(end) = rest.find('"') {
            routes.push(rest[..end].to_string());
            rest = &rest[end + 1..];
        }
    }
    routes
}

#[test]
fn openapi_spec_is_valid_openapi_3_1() {
    for rel in ["docs/specifications/http-api.openapi.yml", "docs/user/definitions/http-api.openapi.yml"] {
        let raw = std::fs::read_to_string(Path::new(ROOT).join(rel)).unwrap();
        let errors = docs_gen::validate_openapi_3_1(&raw);
        assert!(errors.is_empty(), "{rel} OpenAPI 3.1 validation errors:\n{}", errors.join("\n"));
    }
}

#[test]
fn openapi_validator_rejects_malformed_spec() {
    let raw = std::fs::read_to_string(Path::new(ROOT).join("docs/specifications/http-api.openapi.yml")).unwrap();

    // 1. Invalid response status code key (e.g. 'apple' on GET /healthz) must fail both validate_openapi_3_1 and check_all.
    let bad_status =
        raw.replacen("'200':\n          description: Process is alive.", "'apple':\n          description: Process is alive.", 1);
    assert_ne!(bad_status, raw, "mutation must change GET /healthz response key");
    let errs = docs_gen::validate_openapi_3_1(&bad_status);
    assert!(
        errs.iter().any(|e| e.contains("invalid OpenAPI response status code key") && e.contains("apple")),
        "expected invalid response code error, got: {errs:?}"
    );

    // 2. Unknown OpenAPI operation field must be rejected.
    let bad_field = raw.replacen("summary: Liveness probe", "summary: Liveness probe\n      bogusField: true", 1);
    let errs = docs_gen::validate_openapi_3_1(&bad_field);
    assert!(
        errs.iter().any(|e| e.contains("disallowed OpenAPI 3.1 field") && e.contains("bogusField")),
        "expected disallowed field error, got: {errs:?}"
    );

    // 3. Invalid OpenAPI field type (e.g. string `"true"` for boolean `requestBody.required`) must be rejected by `oas3`.
    let bad_req_type = raw.replacen("requestBody:\n        required: true", "requestBody:\n        required: \"true\"", 1);
    assert_ne!(bad_req_type, raw, "mutation must change requestBody.required to string");
    let errs = docs_gen::validate_openapi_3_1(&bad_req_type);
    assert!(
        errs.iter().any(|e| e.contains("oas3 OpenAPI 3.1 schema validation failed")),
        "expected oas3 typed validation error for string requestBody.required, got: {errs:?}"
    );

    // 4. check_all must also reject invalid canonical specs even after regenerating docs from them.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for rel in ["docs/specifications/configuration.schema.v1.json", "config.example.toml", "examples/policies/devcontainer.toml"] {
        let dest = root.join(rel);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::copy(Path::new(ROOT).join(rel), dest).unwrap();
    }
    let spec_dest = root.join("docs/specifications/http-api.openapi.yml");
    std::fs::create_dir_all(spec_dest.parent().unwrap()).unwrap();
    std::fs::write(&spec_dest, &bad_status).unwrap();
    docs_gen::write_all(root);
    let problems = docs_gen::check_all(root);
    assert!(
        problems.iter().any(|p| p.contains("invalid OpenAPI response status code key") && p.contains("apple")),
        "expected check_all to reject invalid response code after regeneration, got: {problems:?}"
    );
}

#[test]
fn obsolete_generated_markdown_page_is_detected() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    // Copy the minimal inputs needed by render_all into the scratch tree.
    for rel in [
        "docs/specifications/configuration.schema.v1.json",
        "docs/specifications/http-api.openapi.yml",
        "config.example.toml",
        "examples/policies/devcontainer.toml",
    ] {
        let dest = root.join(rel);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::copy(Path::new(ROOT).join(rel), dest).unwrap();
    }
    docs_gen::write_all(root);
    assert!(docs_gen::check_all(root).is_empty(), "freshly generated scratch tree should pass");

    // Copy a generated reference page to a retired slug; check_all must flag it as obsolete.
    let retired = root.join("docs/user/retired-api.md");
    std::fs::copy(root.join("docs/user/api-reference.md"), &retired).unwrap();
    let problems = docs_gen::check_all(root);
    assert!(
        problems.iter().any(|p| p.contains("docs/user/retired-api.md") && p.contains("obsolete")),
        "expected obsolete generated page error, got: {problems:?}"
    );
}

#[test]
fn downloadable_examples_validate_against_product_parsers() {
    let examples = Path::new(ROOT).join("docs/user/examples");

    // 1. config.example.toml
    let cfg_raw = std::fs::read_to_string(examples.join("config.example.toml")).unwrap();
    let cfg: xolotl::config::Config = toml::from_str(&cfg_raw).expect("parse docs/user/examples/config.example.toml");
    cfg.validate().expect("validate docs/user/examples/config.example.toml");

    // 2. The policies.
    let known: BTreeSet<String> =
        ["claude", "codex", "grok", "opencode-go", "vercel", "mistral", "local"].into_iter().map(String::from).collect();
    let mcp: BTreeSet<String> = ["github-work", "linear"].into_iter().map(String::from).collect();

    for file in ["devcontainer-policy.toml", "hub-policy.toml", "budget-policy.toml"] {
        let raw = std::fs::read_to_string(examples.join(file)).unwrap();
        let policy: xolotl::policy::Policy = toml::from_str(&raw).unwrap_or_else(|e| panic!("parse {file}: {e}"));
        policy.validate(&known, &mcp).unwrap_or_else(|e| panic!("validate {file}: {e}"));
    }

    // 3. mcp-server.toml
    let mcp_raw = std::fs::read_to_string(examples.join("mcp-server.toml")).unwrap();
    let mut value: toml::Value = toml::from_str(&mcp_raw).expect("parse docs/user/examples/mcp-server.toml");
    let table = value.as_table_mut().expect("mcp-server.toml table");
    let name = table.remove("name").and_then(|v| v.as_str().map(str::to_string)).expect("mcp-server.toml name");
    let server: xolotl::config::McpServerConfig = value.try_into().expect("deserialize McpServerConfig");
    server.validate(&name).expect("validate docs/user/examples/mcp-server.toml");
}
