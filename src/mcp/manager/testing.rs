use super::*;
use std::collections::BTreeMap;

/// A server that answers the handshake and `tools/list` with
/// `tools` (bare names), after running `preamble`, and answers any
/// `tools/call` with `called <name>`.
pub(crate) fn fake_server(name: &str, preamble: &str, tools: &[&str]) -> ServerConfig {
    let list = tools
        .iter()
        .map(|t| format!(r#"{{"name":"{t}","inputSchema":{{"type":"object"}}}}"#))
        .collect::<Vec<_>>()
        .join(",");
    let script = format!(
        r#"
            {preamble}
            while IFS= read -r line; do
                id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-06-18","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"fake","version":"1"}}}}}}\n' "$id" ;;
                    *'"method":"tools/list"'*)
                        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{list}]}}}}\n' "$id" ;;
                    *'"method":"tools/call"'*)
                        name=$(printf '%s' "$line" | sed -n 's/.*"name":"\([^"]*\)".*/\1/p')
                        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"called %s"}}]}}}}\n' "$id" "$name" ;;
                esac
            done
            "#
    );
    ServerConfig::stdio(name, "sh", vec!["-c".to_string(), script], BTreeMap::new())
}
