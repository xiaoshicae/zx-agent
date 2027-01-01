use std::time::Duration;

use zx_ai::SystemUpdates;
use zx_ai::openai::{MaxTokensField, ReasoningFormat};

use super::*;
use crate::config::provider::{OPENAI, openai_config};

fn load_text(text: &str) -> Result<Config> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, text).unwrap();
    Config::load(dir.path())
}

fn error(text: &str) -> String {
    format!("{:#}", load_text(text).err().unwrap())
}

#[test]
fn a_missing_file_is_an_empty_one() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::load(dir.path()).unwrap();
    assert_eq!(config.home.as_deref(), Some(dir.path()));
    assert_eq!(config.model, None);
    assert_eq!(config.provider.api, OPENAI);
    assert_eq!(config.provider.api_key, None);
    assert_eq!(config.provider.retry.max_retries, 3);
    assert_eq!(config.execution, LOCAL);
    assert_eq!(config.tool_output.threshold_bytes, Some(8 * 1024));
    // 在主目录下，保留一周。
    assert_eq!(config.tool_output.directory, Path::new("outputs"));
    assert_eq!(
        config.tool_output.max_age,
        Some(std::time::Duration::from_secs(7 * 24 * 60 * 60))
    );
    assert!(config.mcp.is_empty() && config.models.is_empty());
}

#[test]
fn the_model_and_its_provider_are_read_from_the_file() {
    let config = load_text(
        "model = 'm1'\nreasoning = 'high'\nmaxTokens = 512\ntoolTimeoutSecs = 30\napprovalTimeoutSecs = 60\n\
         [provider]\nbaseUrl = 'http://localhost:8000/v1'\n\
         apiKey = 'sk-local'\nsystemUpdates = 'inline'\nreasoningFormat = 'thinking'\n\
         maxTokensField = 'max_completion_tokens'\n\
         fillMissingReasoning = true\npromptCacheKey = true\nidleTimeoutSecs = 15\nmaxRetries = 0\n\
         extraFields = { metadata = { user_id = 'u' }, top_k = 5 }\n\
         headers = { X-Route = 'eu' }",
    )
    .unwrap();
    assert_eq!(config.model.as_deref(), Some("m1"));
    assert_eq!(config.reasoning, Some(Reasoning::High));
    assert_eq!(
        (config.max_tokens, config.tool_timeout),
        (Some(512), Duration::from_secs(30))
    );
    let mut fields = serde_json::Map::new();
    fields.insert("metadata".into(), serde_json::json!({"user_id": "u"}));
    fields.insert("top_k".into(), serde_json::json!(5));
    let provider = &config.provider;
    let openai = openai_config(&provider.options, config.reasoning).unwrap();
    assert_eq!(openai.http.base_url, "http://localhost:8000/v1");
    assert_eq!(provider.api_key.as_deref(), Some("sk-local"));
    assert_eq!(openai.body.system_updates, SystemUpdates::Inline);
    assert_eq!(openai.body.reasoning_format, ReasoningFormat::Thinking);
    assert_eq!(openai.body.max_tokens_field, MaxTokensField::MaxCompletionTokens);
    assert!(openai.body.fill_missing_reasoning && openai.body.prompt_cache_key);
    assert_eq!(openai.body.extra_fields, fields);
    assert_eq!(openai.http.headers, [("X-Route".to_string(), "eu".to_string())]);
    assert_eq!(openai.http.idle_timeout, Duration::from_secs(15));
    assert_eq!(provider.retry.max_retries, 0);
    assert_eq!(config.approval_timeout, Duration::from_secs(60));
}

#[test]
fn secret_files_are_relative_to_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "secretFiles = ['token', '/run/secrets/other']").unwrap();
    let config = Config::load(dir.path()).unwrap();
    assert_eq!(
        config.secret_files,
        [dir.path().join("token"), PathBuf::from("/run/secrets/other")]
    );
}

#[test]
fn a_syntax_error_names_its_place_without_quoting_the_line() {
    // 漏了引号的凭据：错误会进 stderr 与日志。
    let error = error("model = 'm'\n[provider]\napiKey = sk-secret\n");
    assert!(error.contains("line 3, column 10: "), "{error}");
    assert!(!error.contains("sk-secret"), "{error}");
}

#[test]
fn an_invalid_value_is_an_error_that_names_its_key() {
    for (text, expected) in [
        ("toolTimeoutSecs = 0", "toolTimeoutSecs must be greater than zero"),
        ("maxTokens = 0", "maxTokens must be greater than zero"),
        (
            "[provider]\nidleTimeoutSecs = 0",
            "provider.idleTimeoutSecs must be greater than zero",
        ),
        (
            "approvalTimeoutSecs = 0",
            "approvalTimeoutSecs must be greater than zero",
        ),
        (
            "[provider]\nheaders = { Authorization = 'Bearer x' }",
            "provider.headers: Authorization",
        ),
        (
            "[provider]\nheaders = { ' ' = 'x' }",
            "provider.headers: a header has no name",
        ),
        (
            "[provider]\nextraFields = { ' ' = 1 }",
            "provider.extraFields: a field has no name",
        ),
        ("[provider]\nextraFields = { seed = 1, seed = 2 }", "duplicate key"),
        ("[provider]\nextraFields = 'seed=1'", "invalid type"),
        ("[provider]\nmaxRetries = -1", "maxRetries"),
        ("secretFiles = ['']", "secretFiles: an entry must not be empty"),
        ("maxTokens = 'many'", "maxTokens"),
    ] {
        let error = error(text);
        assert!(error.contains(expected), "{text}: {error}");
    }
}

#[test]
fn unknown_keys_and_invalid_values_are_errors_that_name_the_file() {
    for (text, expected) in [
        ("typo = true", "unknown field `typo`"),
        // key 写在 `apiKey` 中，原样或写成占位符。
        ("[provider]\napiKeyEnv = 'KEY'", "unknown field `apiKeyEnv`"),
        ("[toolOutput]\nthreshold_bytes = 256", "unknown field `threshold_bytes`"),
        ("[toolOutput]\nmaxAgeDays = -1", "expected u32"),
        ("model = ' '", "model must not be empty"),
        ("reasoning = 'hard'", "unknown reasoning level"),
        ("[provider]\nsystemUpdates = 'merge'", "in `systemUpdates`"),
        ("[provider]\nreasoningFormat = 'x'", "in `reasoningFormat`"),
        (
            "reasoning = 'low'\n[provider]\nextraFields = { reasoning_effort = 'high' }",
            "provider.extraFields.reasoning_effort conflicts with reasoning",
        ),
        (
            "[provider]\nmaxTokensField = 'max_output_tokens'",
            "in `maxTokensField`",
        ),
        ("[provider]\nbaseUrl = ''", "provider.baseUrl must not be empty"),
        ("execution = ' '", "execution must not be empty"),
    ] {
        let error = error(text);
        assert!(error.contains(expected), "{text}: {error}");
        assert!(error.contains("config.toml"), "{text}: {error}");
    }
}

#[test]
fn container_execution_reads_its_settings_and_defaults_to_local() {
    let config = load_text(
        "execution = 'container'\n[container]\nimage = 'debian:bookworm-slim'\nuser = '1000:1000'\nmemory = '512m'\n\
         pidsLimit = 64\nnetwork = 'none'\nworkspace = 'readOnly'\nrootfs = 'readOnly'",
    )
    .unwrap();
    assert_eq!(config.execution, CONTAINER);
    assert_eq!(
        config.container,
        ContainerSettings {
            image: Some("debian:bookworm-slim".into()),
            user: Some("1000:1000".into()),
            memory: Some("512m".into()),
            pids_limit: Some(64),
            network: Some("none".into()),
            workspace: Some(Access::ReadOnly),
            rootfs: Some(Access::ReadOnly),
        }
    );
    // 不设置时，隔离设置交给执行环境，其默认值是开放的。
    let open = load_text("execution = 'container'\n[container]\nimage = 'x'").unwrap();
    assert_eq!(
        (open.container.network, open.container.workspace, open.container.rootfs),
        (None, None, None)
    );
}

#[test]
fn container_settings_are_refused_with_the_reason() {
    for (text, expected) in [
        (
            "[container]\nimage = 'x'\nuser = 'root'",
            "container.user \"root\" is root; commands must run as an unprivileged user",
        ),
        (
            "execution = 'container'\n[container]\nimage = 'x'\nuser = '0:0'",
            "container.user \"0:0\" is root",
        ),
        ("[container]\nimage = ' '", "container.image must not be empty"),
        (
            "[container]\nimage = 'x'\nuser = ''",
            "container.user must not be empty",
        ),
        (
            "[container]\nimage = 'x'\nnetwork = 'container:other'",
            "container.network \"container:other\" could share a network namespace",
        ),
        (
            "[container]\nimage = 'x'\nnetwork = ' '",
            "container.network must not be empty",
        ),
        ("[container]\nimage = 'x'\nworkspace = 'ro'", "unknown variant `ro`"),
        ("[container]\nimage = 'x'\nrootfs = 'w'", "unknown variant `w`"),
        (
            "[container]\nimage = 'x'\npidsLimit = 0",
            "container.pidsLimit must be greater than zero",
        ),
        (
            "[container]\nimage = 'x'\nnetwork = 'host'",
            "container.network \"host\" could share a network namespace outside the sandbox",
        ),
        (
            "execution = 'container'",
            "execution = \"container\" needs container.image",
        ),
    ] {
        let error = error(text);
        assert!(error.contains(expected), "{text}: {error}");
    }
}

#[test]
fn output_settings_replace_the_defaults() {
    let config = load_text("[toolOutput]\ndirectory = 'results'\nthresholdBytes = 0").unwrap();
    assert_eq!(config.tool_output.directory, Path::new("results"));
    assert_eq!(config.tool_output.threshold_bytes, None);
    // 结果按整天保留，为 0 时永久保留。
    let days = |text: &str| load_text(text).unwrap().tool_output.max_age;
    assert_eq!(
        days("[toolOutput]\nmaxAgeDays = 2"),
        Some(std::time::Duration::from_secs(2 * 24 * 60 * 60))
    );
    assert_eq!(days("[toolOutput]\nmaxAgeDays = 0"), None);
}

#[test]
fn the_stores_refusals_of_output_settings_name_their_keys() {
    for (text, expected) in [
        (
            "[toolOutput]\nthresholdBytes = 1",
            "toolOutput.thresholdBytes must be 0, which keeps results inline, or 256..=1048576 (toolOutput.maxFileBytes)",
        ),
        (
            "[toolOutput]\nmaxFileBytes = 1000\nthresholdBytes = 2000",
            "or 256..=1000 (toolOutput.maxFileBytes)",
        ),
        (
            "[toolOutput]\nmaxFileBytes = 1048577",
            "toolOutput.maxFileBytes must be 1..=1048576",
        ),
        ("[toolOutput]\ndirectory = ''", "toolOutput.directory must not be empty"),
    ] {
        let error = error(text);
        assert!(error.contains(expected), "{text}: {error}");
        assert!(!error.contains("threshold_bytes") && !error.contains("None"), "{error}");
    }
}

#[test]
fn models_are_known_by_id_and_their_prices_checked() {
    let config = load_text("[[models]]\nid = 'm'\ncontextWindow = 1000\ncost = { input = 1.0, output = 2.0 }").unwrap();
    assert_eq!(config.models["m"].context_window, Some(1000));
    for (text, expected) in [
        ("[[models]]\nid = ' '", "an entry has no id"),
        (
            "[[models]]\nid = 'm'\ncontextWindow = 0",
            "contextWindow must be greater than zero",
        ),
        (
            "[[models]]\nid = 'm'\ncost = { input = -1.0, output = 0.0 }",
            "prices must be zero or more",
        ),
        (
            "[[models]]\nid = 'm'\ncost = { input = 1.0, output = 2.0, cache_read = 0.5 }",
            "unknown field `cache_read`",
        ),
        (
            "[[models]]\nid = 'm'\ncontextWindow = 1000\n[[models]]\nid = 'm'\ncontextWindow = 2000",
            "more than one [[models]] entry has the id \"m\"",
        ),
    ] {
        let error = error(text);
        assert!(error.contains(expected), "{text}: {error}");
    }
}

#[test]
fn a_model_takes_images_only_when_its_input_says_so() {
    let config = load_text(
        "[[models]]\nid = 'plain'\n[[models]]\nid = 'text'\ninput = ['text']\n\
         [[models]]\nid = 'seeing'\ninput = ['text', 'image']",
    )
    .unwrap();
    assert!(!config.models["plain"].takes_images, "text alone by default, as in pi");
    assert!(!config.models["text"].takes_images);
    assert!(config.models["seeing"].takes_images);
    for (text, expected) in [
        (
            "[[models]]\nid = 'm'\ninput = ['image']",
            "models.m: input must include \"text\"",
        ),
        (
            "[[models]]\nid = 'm'\ninput = ['text', 'video']",
            "unknown variant `video`",
        ),
    ] {
        let error = error(text);
        assert!(error.contains(expected), "{text}: {error}");
    }
}

const PROM: &str = "[[mcp]]\nname = 'prom'\nurl = 'https://prom.example/mcp'\ntoken = 'prom-token'\n\
                    tools = ['query', 'range']\ntimeoutSecs = 30\n";

#[test]
fn mcp_servers_are_read_from_the_file() {
    let config = load_text(PROM).unwrap();
    let [prom] = &config.mcp[..] else {
        panic!("one server is configured")
    };
    assert_eq!(
        (prom.name.as_str(), prom.url.as_str()),
        ("prom", "https://prom.example/mcp")
    );
    assert_eq!(prom.token.as_deref(), Some("prom-token"));
    assert_eq!(prom.tools, ["query", "range"]);
    assert!(prom.headers.is_empty() && !prom.trust_read_only);
    assert_eq!(prom.timeout_secs, Some(30));
    assert_eq!(config.mcp_tool_names().unwrap(), ["prom__query", "prom__range"]);
    // 原样写出的 token 同样是凭据。
    assert_eq!(config.credentials.values, ["prom-token"]);
}

#[test]
fn an_error_about_a_value_does_not_show_it() {
    // 每个环境都有的变量，这样测试无须设置变量；值里有引号时，也不能漏出后半段。
    let path = std::env::var("PATH").unwrap();
    for text in [
        "[provider]\nheaders = 'Bearer \"${PATH}\" tail'\n",
        "[provider]\nidleTimeoutSecs = 'Bearer \"${PATH}\" tail'\n",
        "[[mcp]]\nname = 'm'\nurl = 'https://x'\ntools = ['t']\nheaders = 'Bearer \"${PATH}\" tail'\n",
        "[[mcp]]\nname = 'm'\nurl = 'https://x'\ntools = ['t']\nheaders = 'Bearer \"secret\" tail'\n",
    ] {
        let error = error(text);
        assert!(error.contains("invalid type: string, expected"), "{error}");
        for shown in [path.as_str(), "secret", "Bearer", "tail"] {
            assert!(!error.contains(shown), "{shown}: {error}");
        }
    }
}

#[test]
fn a_placeholder_may_stand_where_only_some_words_are_accepted() {
    let text = |default| format!("[container]\nimage = 'i'\nworkspace = '${{ZX_APP_TEST_UNSET_ACCESS:-{default}}}'\n");
    assert_eq!(
        load_text(&text("readOnly")).unwrap().container.workspace,
        Some(Access::ReadOnly)
    );
    let error = error("[container]\nimage = 'i'\nworkspace = 'sometimes'\n");
    assert!(error.contains("line 3"), "{error}");
}

#[test]
fn what_a_host_provider_reads_from_variables_counts_as_credentials() {
    let settings = "secretKey = '${PATH}'\nregion = 'eu'\n";
    let credentials = |api: &str| {
        load_text(&format!("[provider]\napi = '{api}'\n{settings}"))
            .unwrap()
            .credentials
    };
    assert_eq!(credentials("mine").variables, ["PATH"]);
    assert_eq!(credentials("mine").values, [std::env::var("PATH").unwrap()]);
}

#[test]
fn an_mcp_server_sends_its_headers_and_trusts_its_read_only_tools_when_told() {
    // 每个环境都有的变量，这样测试无须设置变量。
    let path = std::env::var("PATH").unwrap();
    let text = format!(
        "{PROM}headers = {{ X-Scope-OrgID = 'tenant-a', X-Api-Key = 'Key ${{PATH}}' }}\ntrustReadOnly = true\n"
    );
    let config = load_text(&text).unwrap();
    let server = &config.mcp[0];
    assert!(server.trust_read_only);
    assert_eq!(server.headers["X-Api-Key"], format!("Key {path}"));
    // 引用变量的请求头是凭据；原样写出的不是。
    assert_eq!(config.credentials.variables, ["PATH"]);
    assert_eq!(
        config.credentials.values,
        // 按键的顺序：`headers` 在 `token` 之前。
        [format!("Key {path}"), "prom-token".to_string()]
    );
}

#[test]
fn a_server_url_that_names_a_variable_is_a_credential() {
    // 每个环境都有的变量，这样测试无须设置变量。
    let path = std::env::var("PATH").unwrap();
    for (text, url) in [
        (
            "[provider]\nbaseUrl = 'https://gateway.example/${PATH}'\n",
            "https://gateway.example/",
        ),
        (
            "[[mcp]]\nname = 'prom'\nurl = 'https://prom.example/${PATH}'\ntools = ['query']\n",
            "https://prom.example/",
        ),
    ] {
        let config = load_text(text).unwrap();
        assert_eq!(config.credentials.variables, ["PATH"], "{text}");
        assert_eq!(config.credentials.values, [format!("{url}{path}")], "{text}");
    }
}

#[test]
fn every_string_of_the_file_may_name_a_variable_and_only_the_api_key_may_be_unset() {
    let path = std::env::var("PATH").unwrap();
    let config = load_text("model = 'm-${PATH}-$$'\n[provider]\napiKey = '${ZX_APP_TEST_UNSET_KEY}'\n").unwrap();
    assert_eq!(config.model, Some(format!("m-{path}-$")));
    assert_eq!(config.provider.api_key.as_deref(), Some(""));
    assert_eq!(config.credentials.variables, ["ZX_APP_TEST_UNSET_KEY"]);
    let unset = error("model = '${ZX_APP_TEST_UNSET_MODEL}'");
    assert!(
        unset.contains("model: names ${ZX_APP_TEST_UNSET_MODEL}, which is not set"),
        "{unset}"
    );
    // 占位符只代表文本：数字要写成数字。
    assert!(error("maxTokens = '${PATH}'").contains("invalid type"));
}

#[test]
fn malformed_mcp_settings_are_refused() {
    let server = |fields: &str| format!("[[mcp]]\nname = 'prom'\nurl = 'https://prom.example/mcp'\n{fields}\n");
    for (text, expected) in [
        (server("tools = []"), "tools lists no tool"),
        (
            server("tools = ['query']\nallowTools = ['query']"),
            "unknown field `allowTools`",
        ),
        (
            server("tools = ['query']\ntimeoutSecs = 0"),
            "timeoutSecs must be greater than zero",
        ),
        (
            server("tools = ['query']\nmaxTimeoutSecs = 600"),
            "unknown field `maxTimeoutSecs`",
        ),
        (server("tools = ['query']\ntokenEnv = 'T'"), "unknown field `tokenEnv`"),
        (server("tools = ['a.b', 'a_b']"), "like another of its tools"),
        (server(&format!("tools = ['{}']", "x".repeat(64))), "longer than 64"),
        (
            format!("{}{}", server("tools = ['query']"), server("tools = ['range']")),
            "more than one MCP server",
        ),
        (
            "[[mcp]]\nname = 'Prom'\nurl = 'https://prom.example/mcp'\ntools = ['query']\n".to_string(),
            "must be ASCII lowercase",
        ),
        (
            server("tools = ['query']\nheaders = { Accept = 'text/plain' }"),
            "header \"Accept\" is set by the transport",
        ),
        (
            server("tools = ['query']\ntoken = 't'\nheaders = { Authorization = 'A' }"),
            "header \"Authorization\" is set by the token",
        ),
        (
            server("tools = ['query']\nheaders = { X-A = '1', x-a = '2' }"),
            "is given more than once",
        ),
        (
            server("tools = ['query']\nheaders = { 'X A' = '1' }"),
            "header \"X A\" is not a valid header name",
        ),
        (
            server("tools = ['query']\nheaders = { X-Api-Key = '${ZX_APP_TEST_UNSET_KEY}' }"),
            "mcp[0].headers.X-Api-Key: names ${ZX_APP_TEST_UNSET_KEY}, which is not set",
        ),
        (server("tools = ['query']\ntrustReadOnly = 'yes'"), "invalid type"),
    ] {
        let error = error(&text);
        assert!(error.contains(expected), "{text}\n{error}");
    }
}

#[test]
fn the_file_is_read_within_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::create_dir(&path).unwrap();
    assert!(Config::load(dir.path()).is_err());
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, format!("# {}", "x".repeat(64 * 1024))).unwrap();
    assert!(format!("{:#}", Config::load(dir.path()).err().unwrap()).contains("exceeds"));
}

#[test]
fn proxy_gives_the_proxies_in_place_of_the_environments() {
    assert_eq!(load_text("").unwrap().proxy, Proxy::FromEnvironment);
    let config = load_text(
        "[proxy]\nhttp = 'http://proxy.internal:3128'\nhttps = 'http://user:secret@proxy.internal:3128'\n\
         noProxy = ['localhost', '.svc.cluster.local']\n",
    )
    .unwrap();
    assert_eq!(
        config.proxy,
        Proxy::Through(Proxies {
            http: Some("http://proxy.internal:3128".into()),
            https: Some("http://user:secret@proxy.internal:3128".into()),
            no_proxy: vec!["localhost".into(), ".svc.cluster.local".into()],
        })
    );
    // 带密码的代理是凭据；另一个不是。
    assert_eq!(config.credentials.values, ["http://user:secret@proxy.internal:3128"]);
    // 没有代理的表让所有连接直连，不论环境变量怎么说。
    assert_eq!(
        load_text("[proxy]\n").unwrap().proxy,
        Proxy::Through(Proxies::default())
    );
}

/// 宿主自己配置的 MCP 服务器，带 `token`。
fn built_server(name: &str, token: Option<&str>) -> McpServerSettings {
    McpServerSettings {
        name: name.into(),
        url: "https://mcp.example/mcp".into(),
        token: token.map(String::from),
        headers: BTreeMap::from([("X-Scope-OrgID".to_string(), "tenant-a".to_string())]),
        tools: vec!["query".into()],
        trust_read_only: false,
        timeout_secs: None,
    }
}

#[test]
fn the_tokens_and_the_proxies_with_a_user_of_a_built_configuration_are_credentials() {
    let config = Config {
        mcp: vec![
            built_server("prom", Some("prom-token")),
            built_server("open", None),
            built_server("logs", Some("logs-token")),
        ],
        proxy: Proxy::Through(Proxies {
            http: Some("http://proxy.internal:3128".into()),
            https: Some("http://user:secret@proxy.internal:3128".into()),
            no_proxy: vec!["localhost".into()],
        }),
        ..Config::default()
    };
    // 不带用户名的代理不是凭据，请求头也不是：请求头只有宿主说明时才算。
    assert_eq!(
        config.credential_values(),
        ["prom-token", "logs-token", "http://user:secret@proxy.internal:3128"]
    );
    assert!(Config::default().credential_values().is_empty());
}

#[test]
fn the_values_tell_the_same_tokens_and_proxies_as_the_reading_of_the_file() {
    let config = load_text(&format!(
        "{PROM}[proxy]\nhttp = 'http://user:secret@proxy.internal:3128'\nhttps = 'http://proxy.internal:3128'\n"
    ))
    .unwrap();
    // 文件的键按顺序读取，`mcp` 在 `proxy` 之前，值也一样。
    assert_eq!(config.credential_values(), config.credentials.values);
}

#[test]
fn a_proxy_that_is_not_the_http_url_of_one_is_refused_by_its_key() {
    let refused = error("[proxy]\nhttps = 'https://proxy.internal:3128'\n");
    assert!(
        refused.contains("proxy.https must be an http:// URL of the proxy, not https://"),
        "{refused}"
    );
    let refused = error("[proxy]\nhttp = 'proxy.internal:3128'\n");
    assert!(
        refused.contains("proxy.http must be the http:// URL of the proxy, as http://host:port"),
        "{refused}"
    );
    // 检查不引用 URL，因为其中可能有密码。
    let refused = error("[proxy]\nhttps = 'http://user:secret@proxy.internal:3128/path'\n");
    assert!(
        refused.contains("proxy.https must end with the host and port") && !refused.contains("secret"),
        "{refused}"
    );
    assert!(error("[proxy]\nftp = 'http://proxy.internal:3128'\n").contains("unknown field `ftp`"));
}
