+++
# 在常驻 Pod 里替换内置的 assistant，供 chat 与 zx-im 使用。zx-agent 不了解 kubectl，
# 所以这个文件把它的只读命令加进不经审批直接执行的命令，并限制它们的选项。
# 正文留空，沿用 assistant 的提示词。
extends = "assistant"
# 不带 edit_file 与 write_file：这个 Pod 用来查看集群，不用来改文件。也不带 grep、find 与 ls，
# 它们不经审批就能搜索：搜索走 bash 与它的检查（docs/SECURITY.md 的“工具”）。
tools = ["bash", "read_file", "read_skill", "read_output"]

[permissions]
ask = ["bash"]
# 替换 assistant 的列表，所以在这里重复它的命令。
allow = [
  "bash(kubectl get)",
  "bash(kubectl describe)",
  "bash(kubectl logs)",
  "bash(kubectl top)",
  "bash(kubectl events)",
  "bash(kubectl explain)",
  "bash(kubectl api-resources)",
  "bash(kubectl version)",
  "bash(kubectl config get-contexts)",
  "bash(kubectl config current-context)",
  "bash(grep)",
  "bash(head)",
  "bash(tail)",
  "bash(wc)",
  "bash(jq)",
]
# `allowExcept` 沿用 assistant 的：其中的 `"secret"` 让提到 Secret 的命令都要审批。

# kubectl 的命令不经审批时可以带的选项：它们决定读什么、怎样显示。带其他选项的都要审批，
# 其中有把请求发往别处的（`--server`）、换用别的凭据的（`--kubeconfig`、`--token`、`--user`、
# `--as`）、跳过证书检查的（`--insecure-skip-tls-verify`）、写文件的（`--profile-output`、
# `--cache-dir`）、读任意 API 路径的（`--raw`）与读清单的（`--filename`）。
# 按 kubectl v1.36.1 核对过：它会把 kubeconfig 的 token 发往 `--server` 给出的 HTTPS 地址。
[permissions.allowOptions.kubectl]
long = [
  "namespace",
  "context",
  "request-timeout",
  "all-namespaces",
  "output",
  "selector",
  "field-selector",
  "label-columns",
  "show-labels",
  "show-kind",
  "no-headers",
  "sort-by",
  "chunk-size",
  "ignore-not-found",
  "show-managed-fields",
  "subresource",
  "show-events",
  "for",
  "types",
  "container",
  "previous",
  "since",
  "since-time",
  "tail",
  "timestamps",
  "all-containers",
  "all-pods",
  "prefix",
  "limit-bytes",
  "max-log-requests",
  "ignore-errors",
  "pod-running-timeout",
  "containers",
  "sum",
  "use-protocol-buffers",
  "show-capacity",
  "show-swap",
  "recursive",
  "api-version",
  "api-group",
  "cached",
  "categories",
  "namespaced",
  "verbs",
  "client",
]
shortWithValue = ["n", "o", "l", "L", "c"]
shortFlags = ["A", "p", "R"]
+++
