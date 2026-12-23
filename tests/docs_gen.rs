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

    let missing_in_spec: Vec<_> = code_paths.difference(&spec_paths).cloned().collect();
    let extra_in_spec: Vec<_> = spec_paths.difference(&code_paths).cloned().collect();
    assert!(
        missing_in_spec.is_empty() && extra_in_spec.is_empty(),
        "OpenAPI routes diverge from src/server/:\nmissing in spec: {missing_in_spec:?}\nextra in spec: {extra_in_spec:?}"
    );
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
    let openapi_raw = std::fs::read_to_string(Path::new(ROOT).join("docs/specifications/http-api.openapi.yml")).unwrap();
    let doc = &YamlLoader::load_from_str(&openapi_raw).unwrap()[0];

    assert!(doc["openapi"].as_str().is_some_and(|v| v.starts_with("3.1.")), "http-api.openapi.yml must declare OpenAPI 3.1.x");
    assert!(doc["info"]["title"].as_str().is_some_and(|s| !s.is_empty()), "info.title required");
    assert!(doc["info"]["version"].as_str().is_some_and(|s| !s.is_empty()), "info.version required");

    let defined_schemas: BTreeSet<&str> =
        doc["components"]["schemas"].as_hash().expect("components.schemas").keys().filter_map(|k| k.as_str()).collect();
    assert!(!defined_schemas.is_empty(), "components.schemas must define public payload schemas");

    let mut errors = Vec::new();
    let methods = ["get", "post", "put", "delete", "patch"];
    for (path_key, path_item) in doc["paths"].as_hash().expect("paths") {
        let path_str = path_key.as_str().unwrap_or("");
        let mut template_params = BTreeSet::new();
        let mut rest = path_str;
        while let Some(open) = rest.find('{') {
            if let Some(close) = rest[open + 1..].find('}') {
                template_params.insert(&rest[open + 1..open + 1 + close]);
                rest = &rest[open + 2 + close..];
            } else {
                break;
            }
        }
        for method in methods {
            let op = &path_item[method];
            if op.is_badvalue() || op.is_null() {
                continue;
            }
            let op_id = format!("{} {path_str}", method.to_ascii_uppercase());
            if op["summary"].as_str().unwrap_or("").is_empty() {
                errors.push(format!("{op_id}: missing summary"));
            }
            let mut declared_path_params = BTreeSet::new();
            for param in op["parameters"].as_vec().into_iter().flatten() {
                let pname = param["name"].as_str().unwrap_or("");
                let pin = param["in"].as_str().unwrap_or("");
                if pname.is_empty() || pin.is_empty() {
                    errors.push(format!("{op_id}: parameter missing name or in"));
                }
                if param["schema"].is_badvalue() && param["content"].is_badvalue() {
                    errors.push(format!("{op_id}: parameter {pname} must declare schema or content"));
                }
                if pin == "path" {
                    if param["required"].as_bool() != Some(true) {
                        errors.push(format!("{op_id}: path parameter {pname} must set required: true"));
                    }
                    declared_path_params.insert(pname);
                }
            }
            for needed in &template_params {
                if !declared_path_params.contains(needed) {
                    errors.push(format!("{op_id}: path template parameter {{{needed}}} not declared"));
                }
            }
            if !op["requestBody"].is_badvalue() {
                let content = &op["requestBody"]["content"];
                if content.as_hash().is_none_or(|h| h.is_empty()) {
                    errors.push(format!("{op_id}: requestBody must declare non-empty content"));
                } else {
                    check_yaml_refs(content, &defined_schemas, &op_id, &mut errors);
                }
            }
            let Some(responses) = op["responses"].as_hash() else {
                errors.push(format!("{op_id}: missing responses"));
                continue;
            };
            if responses.is_empty() {
                errors.push(format!("{op_id}: responses must not be empty"));
            }
            for (code_yaml, resp) in responses {
                let code = code_yaml.as_str().unwrap_or("");
                if resp["description"].as_str().unwrap_or("").is_empty() {
                    errors.push(format!("{op_id} response {code}: missing description"));
                }
                if !code.starts_with('3') && resp["content"].as_hash().is_none_or(|h| h.is_empty()) {
                    errors.push(format!("{op_id} response {code}: missing response content schema"));
                }
                check_yaml_refs(resp, &defined_schemas, &format!("{op_id} response {code}"), &mut errors);
            }
        }
    }
    assert!(errors.is_empty(), "OpenAPI 3.1 validation errors:\n{}", errors.join("\n"));
}

fn check_yaml_refs(node: &yaml_rust2::Yaml, defined: &BTreeSet<&str>, ctx: &str, errors: &mut Vec<String>) {
    match node {
        yaml_rust2::Yaml::Hash(map) => {
            for (k, v) in map {
                if k.as_str() == Some("$ref") {
                    if let Some(r) = v.as_str() {
                        match r.strip_prefix("#/components/schemas/") {
                            Some(name) if defined.contains(name) => {}
                            _ => errors.push(format!("{ctx}: unresolved $ref {r}")),
                        }
                    }
                } else {
                    check_yaml_refs(v, defined, ctx, errors);
                }
            }
        }
        yaml_rust2::Yaml::Array(items) => {
            for item in items {
                check_yaml_refs(item, defined, ctx, errors);
            }
        }
        _ => {}
    }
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

    // 2. devcontainer-policy.toml and hub-policy.toml
    let known: BTreeSet<String> =
        ["claude", "codex", "grok", "opencode-go", "vercel", "mistral", "local"].into_iter().map(String::from).collect();
    let mcp: BTreeSet<String> = ["github-work", "linear"].into_iter().map(String::from).collect();

    for file in ["devcontainer-policy.toml", "hub-policy.toml"] {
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
