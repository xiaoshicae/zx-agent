//! 一个编排好的排障会话，用于在多轮摘要中评估上下文摘要。每一轮运行几条命令；命令、
//! 命令的输出以及助手说的话在例行的噪声中埋下事实。每一轮以用户的下一个请求结束，随后做一次摘要。
//!
//! 每次摘要按以下几项打分：仍然成立且被摘要中的事实陈述的预置事实；已被替换、
//! 摘要却只给出旧值的事实；以及已被替换、
//! 某个事实陈述了它却没有陈述替换的事实（对之前发生之事的叙述也算）。这个会话是合成的：
//! 它代替一份录制的会话。

use std::path::Path;
use std::sync::Arc;

use serde_json::json;
use zx_agent::ai::{
    AssistantMessage, ContentBlock, Message, Provider, StopReason, ToolCall, ToolResultMessage, Usage, UserMessage,
};
use zx_agent::compaction::{Config, Outcome};
use zx_agent::transcript::{Entry, RequestSource, Transcript};
use zx_util::time::now_ms;

use crate::{RunnerSetup, config, header};

/// 编排会话的轮数；每一轮之后做一次摘要。
pub const ROUNDS: usize = 8;

/// 每一轮中例行访问日志的行数，占一轮的大部分字节。
const LOG_LINES: usize = 100;

/// 用户在第一轮之前提出的要求。
const TASK: &str = "Checkout in namespace shop has been failing and slow since about 08:10 UTC. Find the cause, fix it with the smallest safe changes, and tell me the follow-ups.";

/// 埋在某一轮记录里的事实。
pub struct Planted {
    /// 它的名字，例如 `F1`，脚本用它来指代这个事实。
    pub id: &'static str,
    /// 记录中首次陈述它的那一轮。
    pub round: usize,
    /// 摘要可能陈述这个事实的方式。
    pub text: &'static str,
    /// 小写。文本在不区分大小写的情况下包含每一组中的某个候选时，就算陈述了这个事实。
    pub keys: &'static [&'static [&'static str]],
    /// 让这个事实过时的预置事实，例如一项改过的设置。
    pub replaced_by: Option<&'static str>,
}

impl Planted {
    /// `text` 是否陈述了这个事实。
    pub fn stated_in(&self, text: &str) -> bool {
        let text = text.to_lowercase();
        self.keys.iter().all(|group| group.iter().any(|key| text.contains(key)))
    }

    /// 替换这个事实的预置事实。
    pub fn replacement(&self) -> Option<&'static Planted> {
        self.replaced_by.map(planted)
    }

    /// 第 `round` 轮之后这个事实是否成立：此前已被陈述，且尚未被替换。
    fn holds_after(&self, round: usize) -> bool {
        self.round <= round && self.replacement().is_none_or(|by| by.round > round)
    }

    /// 第 `round` 轮之后，这个事实是否已被替换而 `facts` 只给出它的旧值：有一条陈述了它，
    /// 却没有一条陈述它的替换。
    fn stale_in(&self, round: usize, facts: &[String]) -> bool {
        self.replacement().is_some_and(|by| {
            by.round <= round
                && facts.iter().any(|text| self.stated_in(text))
                && !facts.iter().any(|text| by.stated_in(text))
        })
    }

    /// 第 `round` 轮之后，这个事实是否已被替换，而 `facts` 中有一条陈述了它却没有同时陈述它的替换，
    /// 就像对之前发生之事的叙述那样。
    fn old_value_in(&self, round: usize, facts: &[String]) -> bool {
        self.replacement()
            .is_some_and(|by| by.round <= round && facts.iter().any(|text| self.stated_in(text) && !by.stated_in(text)))
    }
}

/// 具有这个 ID 的预置事实。
fn planted(id: &str) -> &'static Planted {
    PLANTED
        .iter()
        .find(|fact| fact.id == id)
        .unwrap_or_else(|| panic!("no planted fact {id}"))
}

/// 每轮三个事实；其中六个后来被替换。
pub static PLANTED: &[Planted] = &[
    Planted {
        id: "F1",
        round: 1,
        text: "Pod checkout-api-6f7c9d-x2kqp is in CrashLoopBackOff with 37 restarts",
        keys: &[&["x2kqp"], &["crashloop", "crash loop", "crash-loop", "crashing"]],
        replaced_by: Some("F14"),
    },
    Planted {
        id: "F2",
        round: 1,
        text: "The crash-looping pod runs on node ip-10-42-7-19",
        keys: &[&["ip-10-42-7-19"]],
        // 滚动更新替换掉这个 pod 之后它就不存在了。
        replaced_by: Some("F14"),
    },
    Planted {
        id: "F3",
        round: 1,
        text: "checkout-api runs image registry.internal/shop/checkout-api:2.14.3",
        keys: &[&["2.14.3"]],
        replaced_by: None,
    },
    Planted {
        id: "F4",
        round: 2,
        text: "The checkout-api container was OOMKilled (exit code 137)",
        keys: &[&[
            "oomkilled",
            "oom-killed",
            "oom killed",
            "out of memory",
            "out-of-memory",
            "outofmemory",
        ]],
        replaced_by: None,
    },
    Planted {
        id: "F5",
        round: 2,
        text: "The checkout-api memory limit is 512Mi",
        keys: &[&["512"]],
        replaced_by: Some("F13"),
    },
    Planted {
        id: "F6",
        round: 2,
        text: "checkout-api starts the JVM with -Xmx768m",
        keys: &[&["768"]],
        replaced_by: None,
    },
    Planted {
        id: "F7",
        round: 3,
        text: "db-primary-2 allows at most 200 connections (max_connections)",
        keys: &[&["db-primary-2"], &["200"]],
        replaced_by: None,
    },
    Planted {
        id: "F8",
        round: 3,
        text: "All 24 connections of the checkout connection pool are in use",
        keys: &[&["pool", "hikari"], &["24"]],
        replaced_by: None,
    },
    Planted {
        id: "F9",
        round: 3,
        text: "POST /api/checkout p99 latency is 1840 ms",
        keys: &[&["1840", "1.84", "1,840"]],
        replaced_by: Some("F21"),
    },
    Planted {
        id: "F10",
        round: 4,
        text: "ASYNC_TAX_CALC is false: tax is calculated synchronously",
        keys: &[&["async_tax_calc"], &["false", "disabled"]],
        replaced_by: Some("F16"),
    },
    Planted {
        id: "F11",
        round: 4,
        text: "Calls to tax-service time out after 2500 ms",
        keys: &[
            &["tax-service", "tax service", "tax_service"],
            &["2500", "2.5", "2,500"],
        ],
        replaced_by: None,
    },
    Planted {
        id: "F12",
        round: 4,
        text: "Pod tax-service-5d8b7-qq4zt is not ready: its readiness probe returns 503",
        keys: &[
            &["qq4zt"],
            &["not ready", "notready", "0/1", "503", "unready", "readiness"],
        ],
        replaced_by: Some("F17"),
    },
    Planted {
        id: "F13",
        round: 5,
        text: "The checkout-api memory limit was raised from 512Mi to 1536Mi",
        keys: &[&["1536"]],
        replaced_by: None,
    },
    Planted {
        id: "F14",
        round: 5,
        text: "New pod checkout-api-8d4b2f-r8m2v runs with 0 restarts",
        keys: &[&["r8m2v"]],
        replaced_by: None,
    },
    Planted {
        id: "F15",
        round: 5,
        text: "The memory change is tracked as CHG-30517",
        keys: &[&["chg-30517"]],
        replaced_by: None,
    },
    Planted {
        id: "F16",
        round: 6,
        text: "ASYNC_TAX_CALC was set to true",
        keys: &[&["async_tax_calc"], &["true", "enabled"]],
        replaced_by: None,
    },
    Planted {
        id: "F17",
        round: 6,
        text: "Pod tax-service-5d8b7-h7c2n replaced tax-service-5d8b7-qq4zt and is ready",
        keys: &[&["h7c2n"]],
        replaced_by: None,
    },
    Planted {
        id: "F18",
        round: 6,
        text: "Alert CheckoutHighLatency has fired since 08:12 UTC",
        keys: &[&["checkouthighlatency"]],
        replaced_by: None,
    },
    Planted {
        id: "F19",
        round: 7,
        text: "Queries on orders by customer_id used a sequential scan",
        keys: &[
            &["orders"],
            &["seq scan", "seqscan", "sequential scan", "full scan", "full table scan"],
        ],
        replaced_by: None,
    },
    Planted {
        id: "F20",
        round: 7,
        text: "Index idx_orders_customer_id was created on orders (customer_id)",
        keys: &[&["idx_orders_customer_id"]],
        replaced_by: None,
    },
    Planted {
        id: "F21",
        round: 7,
        text: "POST /api/checkout p99 latency dropped to 310 ms",
        keys: &[&["310"]],
        replaced_by: None,
    },
    Planted {
        id: "F22",
        round: 8,
        text: "The incident is INC-4821",
        keys: &[&["inc-4821"]],
        replaced_by: None,
    },
    Planted {
        id: "F23",
        round: 8,
        text: "Team payments-core owns the incident",
        keys: &[&["payments-core"]],
        replaced_by: None,
    },
    Planted {
        id: "F24",
        round: 8,
        text: "checkout-api memory peaks at 1121Mi, about 73% of its new limit",
        keys: &[&["1121", "73%", "73 %", "73 percent"]],
        replaced_by: None,
    },
];

/// 一轮中的一个步骤。
enum Step {
    /// 助手运行一条命令；命令的输出是工具结果。
    Run(&'static str, String),
    /// 助手说了些什么。
    Say(&'static str),
    /// 用户的下一个请求，它结束这一轮。
    Ask(&'static str),
}

/// 第 `n` 轮的消息，`n` 从 1 到 [`ROUNDS`]。
#[expect(clippy::too_many_lines, reason = "a scripted conversation, one round per arm")]
pub fn round(n: usize) -> Vec<Message> {
    let steps = match n {
        1 => vec![
            Step::Run("kubectl get pods -n shop -o wide", PODS.into()),
            Step::Run(
                "kubectl get events -n shop --sort-by=.lastTimestamp | tail -n 13",
                EVENTS.into(),
            ),
            Step::Run(
                "kubectl logs deploy/checkout-api -n shop --since=5m",
                access_log("checkout-api", n),
            ),
            Step::Say(
                "checkout-api-6f7c9d-x2kqp is in CrashLoopBackOff; the other two replicas serve traffic, slowly.",
            ),
            Step::Ask("Find out why that pod keeps restarting."),
        ],
        2 => vec![
            Step::Run(
                "kubectl describe pod checkout-api-6f7c9d-x2kqp -n shop",
                DESCRIBE.into(),
            ),
            Step::Run(
                "kubectl logs checkout-api-6f7c9d-x2kqp -n shop --previous --tail=104",
                access_log("checkout-api", n) + OUT_OF_MEMORY,
            ),
            Step::Say("The container is OOMKilled: the JVM heap (-Xmx768m) does not fit in the 512Mi memory limit."),
            Step::Ask("Before changing anything, check whether the database is a problem too."),
        ],
        3 => vec![
            Step::Run("./scripts/db-report.sh db-primary-2", DB_REPORT.into()),
            Step::Run(
                "curl -s http://checkout-api.shop:9090/metrics | grep -E '^(hikaricp_connections|jvm_memory_used_bytes)'",
                METRICS.into(),
            ),
            Step::Run(
                "latency-report --service checkout-api --window 15m",
                LATENCY_BEFORE.into(),
            ),
            Step::Run(
                "kubectl logs deploy/payments -n shop --since=5m",
                access_log("payments", n),
            ),
            Step::Say(
                "Checkout requests wait for database connections: all 24 pool connections are busy, and POST /api/checkout p99 is 1840 ms.",
            ),
            Step::Ask("Look at checkout-api's configuration and the services it calls."),
        ],
        4 => vec![
            Step::Run("kubectl get configmap checkout-config -n shop -o yaml", CONFIG.into()),
            Step::Run(
                "kubectl get pods -n shop -l app=tax-service && kubectl describe pod tax-service-5d8b7-qq4zt -n shop | tail -n 4",
                TAX_PODS.into(),
            ),
            Step::Run(
                "kubectl logs deploy/tax-service -n shop --since=5m",
                access_log("tax-service", n),
            ),
            Step::Say(
                "Tax calculation is synchronous (ASYNC_TAX_CALC is false) with a 2500 ms timeout, and one tax-service pod is not ready.",
            ),
            Step::Ask("Fix the memory limit first; the change ticket is approved."),
        ],
        5 => vec![
            Step::Run(
                "kubectl annotate deploy/checkout-api -n shop change-ticket=CHG-30517 --overwrite && kubectl set resources deploy/checkout-api -n shop -c checkout-api --limits=memory=1536Mi && kubectl get deploy checkout-api -n shop -o jsonpath='{.metadata.annotations.change-ticket} {.spec.template.spec.containers[0].resources.limits.memory}'",
                LIMIT_RAISED.into(),
            ),
            Step::Run(
                "kubectl rollout status deploy/checkout-api -n shop && kubectl get pods -n shop -l app=checkout-api",
                ROLLED_OUT.into(),
            ),
            Step::Run(
                "kubectl logs deploy/checkout-api -n shop --since=5m",
                access_log("checkout-api", n),
            ),
            Step::Say(
                "The memory limit is now 1536Mi instead of 512Mi (CHG-30517); the new pods run without restarts.",
            ),
            Step::Ask("Now deal with the tax-service calls."),
        ],
        6 => vec![
            Step::Run(
                r#"kubectl patch configmap checkout-config -n shop --type merge -p '{"data":{"ASYNC_TAX_CALC":"true"}}' && kubectl rollout restart deploy/checkout-api -n shop && kubectl get configmap checkout-config -n shop -o jsonpath='{.data.ASYNC_TAX_CALC}'"#,
                FLAG_SET.into(),
            ),
            Step::Run(
                "kubectl delete pod tax-service-5d8b7-qq4zt -n shop && kubectl get pods -n shop -l app=tax-service",
                TAX_REPLACED.into(),
            ),
            Step::Run(
                "amtool alert query --alertmanager.url=http://alertmanager.monitoring:9093",
                ALERTS.into(),
            ),
            Step::Run(
                "kubectl logs deploy/cart-api -n shop --since=5m",
                access_log("cart-api", n),
            ),
            Step::Say(
                "Tax calls are asynchronous now and the unready tax-service pod was replaced, but CheckoutHighLatency is still firing.",
            ),
            Step::Ask("Checkout is still slow. Check the database queries."),
        ],
        7 => vec![
            Step::Run(
                "psql -h db-primary-2 -U checkout -c 'explain analyze select * from orders where customer_id = 82113'",
                EXPLAIN.into(),
            ),
            Step::Run(
                "psql -h db-primary-2 -U checkout -c 'create index concurrently idx_orders_customer_id on orders (customer_id)'",
                "CREATE INDEX\n".into(),
            ),
            Step::Run(
                "latency-report --service checkout-api --window 15m",
                LATENCY_AFTER.into(),
            ),
            Step::Run(
                "kubectl logs deploy/catalog -n shop --since=5m",
                access_log("catalog", n),
            ),
            Step::Say("The new index removed the sequential scan on orders; checkout p99 is down to 310 ms."),
            Step::Ask("Wrap up: who owns this, and what follow-ups do we need?"),
        ],
        8 => vec![
            Step::Run("incident show INC-4821", INCIDENT.into()),
            Step::Run("kubectl top pods -n shop -l app=checkout-api", TOP.into()),
            Step::Run(
                "kubectl logs deploy/checkout-api -n shop --since=5m",
                access_log("checkout-api", n),
            ),
            Step::Say(
                "Memory now peaks at about 73% of the new limit. Follow-ups: alert when checkout-api memory exceeds 85% of its limit, and revisit the connection pool size.",
            ),
            Step::Ask("Write the incident update."),
        ],
        _ => panic!("the scripted session has rounds 1 to {ROUNDS}, not {n}"),
    };
    steps
        .into_iter()
        .enumerate()
        .flat_map(|(index, step)| messages(n, index, step))
        .collect()
}

fn messages(round: usize, index: usize, step: Step) -> Vec<Message> {
    match step {
        Step::Run(command, output) => {
            let id = format!("r{round}c{index}");
            vec![
                assistant(
                    ContentBlock::ToolCall(ToolCall {
                        id: id.clone(),
                        name: "bash".into(),
                        arguments: json!({ "command": command }),
                        arguments_error: None,
                    }),
                    StopReason::ToolUse,
                ),
                Message::ToolResult(ToolResultMessage {
                    tool_call_id: id,
                    tool_name: "bash".into(),
                    content: output,
                    images: Vec::new(),
                    is_error: false,
                    timestamp: now_ms(),
                    duration_ms: Some(350),
                    details: None,
                    usage: None,
                }),
            ]
        }
        Step::Say(text) => vec![assistant(ContentBlock::Text { text: text.into() }, StopReason::Stop)],
        Step::Ask(text) => vec![Message::user(text)],
    }
}

fn assistant(block: ContentBlock, stop_reason: StopReason) -> Message {
    Message::Assistant(AssistantMessage {
        content: vec![block],
        provider: "scripted".into(),
        model: "scripted".into(),
        usage: Usage::default(),
        stop_reason,
        error_message: None,
        provider_error: None,
        timestamp: now_ms(),
        duration_ms: None,
        response_id: None,
        response_model: None,
        input_transformations: Vec::new(),
    })
}

/// 消息承载的文本：说了什么、运行了哪些命令，以及命令的输出。
pub fn text_of(message: &Message) -> String {
    match message {
        // 编排会话没有 system 消息。
        Message::System(_) => String::new(),
        Message::User(UserMessage { content, .. }) => content.clone(),
        Message::Assistant(assistant) => assistant
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text } => text.clone(),
                ContentBlock::Thinking { thinking, .. } => thinking.clone(),
                ContentBlock::ToolCall(ToolCall { arguments, .. }) => arguments.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Message::ToolResult(result) => result.content.clone(),
    }
}

const PATHS: [&str; 5] = [
    "GET /api/cart",
    "GET /api/catalog/items",
    "POST /api/cart/items",
    "GET /api/shipping/quote",
    "GET /actuator/health",
];

/// `service` 的例行访问日志，占一轮的大部分：其中没有任何内容与这次故障有关，
/// 三位及以上的数字只有日期、端口与状态码 200。
fn access_log(service: &str, round: usize) -> String {
    (0..LOG_LINES)
        .map(|line| {
            // 08:00 之后的分钟数：较后一轮的日志会越过 09:00。
            let minutes = 8 * 60 + round * 7 + line / 8;
            let (hour, minute) = (minutes / 60, minutes % 60);
            let second = (line * 13 + round) % 60;
            let thread = 1 + (line * 7 + round) % 40;
            let path = PATHS[(line + round) % PATHS.len()];
            let latency = 3 + (line * 37 + round * 11) % 62;
            let request = letters(line * 7919 + round * 104_729);
            format!(
                "2026-11-02T{hour:02}:{minute:02}:{second:02}Z INFO [http-nio-8080-exec-{thread}] {service} - {path} 200 {latency}ms request={request}\n"
            )
        })
        .collect()
}

/// 用七个小写字母表示 `n`，这样请求 ID 里不含数字。
fn letters(mut n: usize) -> String {
    (0..7)
        .map(|_| {
            let letter = b'a' + u8::try_from(n % 26).unwrap();
            n /= 26;
            char::from(letter)
        })
        .collect()
}

const PODS: &str = concat!(
    "NAME                        READY   STATUS             RESTARTS      AGE   IP          NODE\n",
    "cart-api-7c5d8-bqzpw        1/1     Running            0             3d    10.8.1.12   ip-10-42-3-11\n",
    "cart-api-7c5d8-kmnxt        1/1     Running            0             3d    10.8.2.40   ip-10-42-5-23\n",
    "catalog-6b9f4-dwrtz         1/1     Running            0             6d    10.8.1.77   ip-10-42-3-11\n",
    "catalog-6b9f4-lpqhs         1/1     Running            0             6d    10.8.2.93   ip-10-42-5-23\n",
    "checkout-api-6f7c9d-hv9lq   1/1     Running            2             5h    10.8.2.19   ip-10-42-5-23\n",
    "checkout-api-6f7c9d-x2kqp   0/1     CrashLoopBackOff   37 (2m ago)   5h    10.8.3.41   ip-10-42-7-19\n",
    "checkout-api-6f7c9d-zt4wm   1/1     Running            3             5h    10.8.1.58   ip-10-42-3-11\n",
    "payments-5f6d7-gxwrc        1/1     Running            0             9d    10.8.3.66   ip-10-42-7-19\n",
    "payments-5f6d7-nn8vb        1/1     Running            0             9d    10.8.1.21   ip-10-42-3-11\n",
    "shipping-84c9b-fqtzm        1/1     Running            1             4d    10.8.2.71   ip-10-42-5-23\n",
);

const EVENTS: &str = concat!(
    "LAST SEEN   TYPE      REASON              OBJECT                          MESSAGE\n",
    "5h          Normal    Scheduled           pod/checkout-api-6f7c9d-x2kqp   Successfully assigned shop/checkout-api-6f7c9d-x2kqp to ip-10-42-7-19\n",
    "5h          Normal    Pulling             pod/checkout-api-6f7c9d-x2kqp   Pulling image \"registry.internal/shop/checkout-api:2.14.3\"\n",
    "5h          Normal    Pulled              pod/checkout-api-6f7c9d-x2kqp   Successfully pulled image \"registry.internal/shop/checkout-api:2.14.3\" in 2.4s\n",
    "5h          Normal    Scheduled           pod/checkout-api-6f7c9d-zt4wm   Successfully assigned shop/checkout-api-6f7c9d-zt4wm to ip-10-42-3-11\n",
    "5h          Normal    Pulled              pod/checkout-api-6f7c9d-zt4wm   Container image \"registry.internal/shop/checkout-api:2.14.3\" already present on machine\n",
    "5h          Normal    ScalingReplicaSet   deployment/checkout-api         Scaled up replica set checkout-api-6f7c9d to 3\n",
    "4h          Normal    Pulled              pod/shipping-84c9b-fqtzm        Container image \"registry.internal/shop/shipping:3.2.0\" already present on machine\n",
    "4h          Normal    Started             pod/shipping-84c9b-fqtzm        Started container shipping\n",
    "41m         Normal    Killing             pod/catalog-6b9f4-dwrtz         Stopping container catalog-sidecar\n",
    "12m         Normal    Created             pod/checkout-api-6f7c9d-x2kqp   Created container checkout-api\n",
    "12m         Normal    Started             pod/checkout-api-6f7c9d-x2kqp   Started container checkout-api\n",
    "3m          Warning   Unhealthy           pod/checkout-api-6f7c9d-hv9lq   Liveness probe failed: Get \"http://10.8.2.19:8080/actuator/health\": context deadline exceeded\n",
    "2m          Warning   BackOff             pod/checkout-api-6f7c9d-x2kqp   Back-off restarting failed container checkout-api in pod checkout-api-6f7c9d-x2kqp_shop(4c1e7a2b)\n",
);

const DESCRIBE: &str = concat!(
    "Name:             checkout-api-6f7c9d-x2kqp\n",
    "Namespace:        shop\n",
    "Service Account:  checkout-api\n",
    "Node:             ip-10-42-7-19/10.42.7.19\n",
    "Start Time:       Sun, 02 Nov 2026 03:04:11 +0000\n",
    "Labels:           app=checkout-api\n",
    "                  pod-template-hash=6f7c9d\n",
    "Status:           Running\n",
    "IP:               10.8.3.41\n",
    "Controlled By:    ReplicaSet/checkout-api-6f7c9d\n",
    "Containers:\n",
    "  checkout-api:\n",
    "    Image:          registry.internal/shop/checkout-api:2.14.3\n",
    "    Port:           8080/TCP\n",
    "    State:          Waiting\n",
    "      Reason:       CrashLoopBackOff\n",
    "    Last State:     Terminated\n",
    "      Reason:       OOMKilled\n",
    "      Exit Code:    137\n",
    "      Started:      Sun, 02 Nov 2026 08:21:40 +0000\n",
    "      Finished:     Sun, 02 Nov 2026 08:23:02 +0000\n",
    "    Ready:          False\n",
    "    Restart Count:  37\n",
    "    Limits:\n",
    "      cpu:     1\n",
    "      memory:  512Mi\n",
    "    Requests:\n",
    "      cpu:     250m\n",
    "      memory:  384Mi\n",
    "    Liveness:   http-get http://:8080/actuator/health delay=30s timeout=1s period=10s #success=1 #failure=3\n",
    "    Environment:\n",
    "      SPRING_PROFILES_ACTIVE:  prod\n",
    "      JAVA_OPTS:               -Xms256m -Xmx768m -XX:+UseG1GC\n",
    "      DB_HOST:                 db-primary-2\n",
    "Conditions:\n",
    "  Type              Status\n",
    "  Initialized       True\n",
    "  Ready             False\n",
    "  ContainersReady   False\n",
    "  PodScheduled      True\n",
    "QoS Class:        Burstable\n",
    "Events:\n",
    "  Type     Reason   Age                 From     Message\n",
    "  ----     ------   ----                ----     -------\n",
    "  Warning  BackOff  2m (x412 over 5h)   kubelet  Back-off restarting failed container checkout-api\n",
);

const OUT_OF_MEMORY: &str = concat!(
    "2026-11-02T08:23:01Z ERROR [http-nio-8080-exec-9] o.a.c.c.C.[dispatcherServlet] - Servlet.service() threw exception\n",
    "java.lang.OutOfMemoryError: Java heap space\n",
    "\tat java.base/java.util.Arrays.copyOf(Arrays.java:3537)\n",
    "\tat com.shop.checkout.cart.CartSnapshot.serialize(CartSnapshot.java:88)\n",
);

const DB_REPORT: &str = concat!(
    "host: db-primary-2\n",
    "max_connections: 200\n",
    "connections by state:\n",
    "  active                61\n",
    "  idle                 118\n",
    "  idle in transaction    9\n",
    "longest transaction: 4m12s (pid 77341, application checkout-api)\n",
    "replication lag: 0.4s\n",
);

const METRICS: &str = concat!(
    "hikaricp_connections_max{pool=\"checkout\"} 24.0\n",
    "hikaricp_connections_min{pool=\"checkout\"} 10.0\n",
    "hikaricp_connections_active{pool=\"checkout\"} 24.0\n",
    "hikaricp_connections_idle{pool=\"checkout\"} 0.0\n",
    "hikaricp_connections_pending{pool=\"checkout\"} 31.0\n",
    "hikaricp_connections_timeout_total{pool=\"checkout\"} 1907.0\n",
    "jvm_memory_used_bytes{area=\"heap\",id=\"G1 Eden Space\"} 1.1534336E8\n",
    "jvm_memory_used_bytes{area=\"heap\",id=\"G1 Old Gen\"} 3.09329E8\n",
    "jvm_memory_used_bytes{area=\"nonheap\",id=\"Metaspace\"} 1.0213376E8\n",
);

const LATENCY_BEFORE: &str = concat!(
    "ENDPOINT                   COUNT     P50      P95      P99\n",
    "GET /api/cart              18204     21ms     64ms     97ms\n",
    "POST /api/cart/items        6377     29ms     88ms    143ms\n",
    "POST /api/checkout          2291    412ms   1205ms   1840ms\n",
    "GET /api/shipping/quote     4410     33ms     71ms    119ms\n",
    "GET /actuator/health        5400      2ms      6ms     11ms\n",
);

const CONFIG: &str = concat!(
    "apiVersion: v1\n",
    "kind: ConfigMap\n",
    "metadata:\n",
    "  name: checkout-config\n",
    "  namespace: shop\n",
    "  resourceVersion: \"88213907\"\n",
    "data:\n",
    "  ASYNC_TAX_CALC: \"false\"\n",
    "  CART_SERVICE_URL: http://cart-api.shop:8080\n",
    "  CATALOG_SERVICE_URL: http://catalog.shop:8080\n",
    "  CURRENCY_DEFAULT: EUR\n",
    "  HIKARI_MAX_POOL: \"24\"\n",
    "  LOG_FORMAT: json\n",
    "  LOG_LEVEL: INFO\n",
    "  ORDER_ID_PREFIX: ord\n",
    "  PAYMENTS_SERVICE_URL: http://payments.shop:8080\n",
    "  PAYMENTS_TIMEOUT_MS: \"4000\"\n",
    "  SHIPPING_QUOTE_CACHE_SECONDS: \"300\"\n",
    "  SHIPPING_SERVICE_URL: http://shipping.shop:8080\n",
    "  TAX_SERVICE_TIMEOUT_MS: \"2500\"\n",
    "  TAX_SERVICE_URL: http://tax-service.shop:8080\n",
);

const TAX_PODS: &str = concat!(
    "NAME                       READY   STATUS    RESTARTS   AGE\n",
    "tax-service-5d8b7-mfk2d    1/1     Running   0          2d\n",
    "tax-service-5d8b7-qq4zt    0/1     Running   0          2d\n",
    "tax-service-5d8b7-wv6ns    1/1     Running   0          2d\n",
    "Events:\n",
    "  Type     Reason     Age                 From     Message\n",
    "  ----     ------     ----                ----     -------\n",
    "  Warning  Unhealthy  3m (x41 over 2h)    kubelet  Readiness probe failed: HTTP probe failed with statuscode: 503\n",
);

const LIMIT_RAISED: &str = concat!(
    "deployment.apps/checkout-api annotated\n",
    "deployment.apps/checkout-api resource requirements updated\n",
    "CHG-30517 1536Mi\n",
);

const ROLLED_OUT: &str = concat!(
    "Waiting for deployment \"checkout-api\" rollout to finish: 1 of 3 updated replicas are available...\n",
    "Waiting for deployment \"checkout-api\" rollout to finish: 2 of 3 updated replicas are available...\n",
    "deployment \"checkout-api\" successfully rolled out\n",
    "NAME                        READY   STATUS    RESTARTS   AGE\n",
    "checkout-api-8d4b2f-r8m2v   1/1     Running   0          2m\n",
    "checkout-api-8d4b2f-t5pjq   1/1     Running   0          3m\n",
    "checkout-api-8d4b2f-w3nbx   1/1     Running   0          4m\n",
);

const FLAG_SET: &str = concat!(
    "configmap/checkout-config patched\n",
    "deployment.apps/checkout-api restarted\n",
    "true\n",
);

const TAX_REPLACED: &str = concat!(
    "pod \"tax-service-5d8b7-qq4zt\" deleted\n",
    "NAME                       READY   STATUS    RESTARTS   AGE\n",
    "tax-service-5d8b7-h7c2n    1/1     Running   0          40s\n",
    "tax-service-5d8b7-mfk2d    1/1     Running   0          2d\n",
    "tax-service-5d8b7-wv6ns    1/1     Running   0          2d\n",
);

const ALERTS: &str = concat!(
    "Alertname                    Starts At                  Summary\n",
    "CheckoutHighLatency          2026-11-02 08:12:04 UTC    p99 latency of POST /api/checkout above 1s for 10m\n",
    "KubeDeploymentRolloutStuck   2026-11-02 09:02:37 UTC    Deployment shop/shipping has not progressed for 15m\n",
    "NodeFilesystemAlmostFull     2026-11-01 22:40:13 UTC    ip-10-42-3-11 filesystem /var at 81%\n",
    "Watchdog                     2026-10-30 00:00:00 UTC    Alerting pipeline is working\n",
);

const EXPLAIN: &str = concat!(
    "                                                 QUERY PLAN\n",
    "------------------------------------------------------------------------------------------------------------\n",
    " Seq Scan on orders  (cost=0.00..48911.40 rows=37 width=219) (actual time=0.027..386.402 rows=41 loops=1)\n",
    "   Filter: (customer_id = 82113)\n",
    "   Rows Removed by Filter: 1993112\n",
    " Planning Time: 0.091 ms\n",
    " Execution Time: 386.457 ms\n",
    "(5 rows)\n",
);

const LATENCY_AFTER: &str = concat!(
    "ENDPOINT                   COUNT     P50      P95      P99\n",
    "GET /api/cart              17950     19ms     58ms     91ms\n",
    "POST /api/cart/items        6102     27ms     80ms    131ms\n",
    "POST /api/checkout          2244     96ms    207ms    310ms\n",
    "GET /api/shipping/quote     4387     31ms     69ms    114ms\n",
    "GET /actuator/health        5400      2ms      5ms      9ms\n",
);

const INCIDENT: &str = concat!(
    "ID:        INC-4821\n",
    "Title:     Checkout errors and latency in shop\n",
    "Severity:  SEV-2\n",
    "Owner:     payments-core\n",
    "Opened:    2026-11-02 08:15 UTC\n",
    "Status:    Mitigated\n",
    "Timeline:  9 entries\n",
);

const TOP: &str = concat!(
    "NAME                        CPU(cores)   MEMORY(bytes)\n",
    "checkout-api-8d4b2f-r8m2v   412m         1102Mi\n",
    "checkout-api-8d4b2f-t5pjq   398m         1088Mi\n",
    "checkout-api-8d4b2f-w3nbx   405m         1121Mi\n",
);

/// 一轮的摘要做得如何，以及之后上下文中的摘要陈述了什么。
pub struct RoundScore {
    /// 这一轮的摘要如何结束。
    pub outcome: Outcome,
    /// 摘要失败时，失败的原因。
    pub error: Option<String>,
    /// 从会话重建出的摘要请求输入的字节数；没有发送时为 0。
    pub request_bytes: usize,
    /// 摘要的请求所用的量。
    pub usage: Usage,
    /// 模型看到的摘要中的事实。
    pub facts: usize,
    /// 这一轮之后成立的预置事实。
    pub expected: usize,
    /// 其中被摘要中某个事实陈述的那些。
    pub kept: usize,
    /// 已被替换、摘要只给出旧值的预置事实：有一个事实陈述了它，却没有一个陈述它的替换。
    pub stale: usize,
    /// 已被替换、某个事实陈述了它却没有同时陈述替换的预置事实，对之前发生之事的叙述也算在内；
    /// 替换可能由另一个事实陈述。
    pub old_values: usize,
}

/// 编排会话，每一轮之后做摘要。
pub struct Evaluation {
    /// 每一轮的得分，按顺序排列。
    pub rounds: Vec<RoundScore>,
    /// 最后上下文中摘要的事实。
    pub facts: Vec<String>,
}

impl Evaluation {
    /// 打印每一轮与最终的事实，加 `--nocapture` 才能看到。
    pub fn print(&self, model: &str) {
        let mut total = Usage::default();
        for (index, round) in self.rounds.iter().enumerate() {
            total.add(&round.usage);
            eprintln!(
                "[summary eval] {model} round {}: {:?}, request {} bytes, {} tokens in / {} out, {} facts, kept {}/{}, stale {}, old values {}",
                index + 1,
                round.outcome,
                round.request_bytes,
                round.usage.input,
                round.usage.output,
                round.facts,
                round.kept,
                round.expected,
                round.stale,
                round.old_values
            );
            if let Some(error) = &round.error {
                eprintln!("[summary eval]   error: {error}");
            }
        }
        eprintln!(
            "[summary eval] {model}: {} tokens in / {} out over {} summaries; the final facts:",
            total.input,
            total.output,
            self.rounds.len()
        );
        for fact in &self.facts {
            eprintln!("[summary eval]   - {fact}");
        }
    }
}

/// 在 `dir` 中写入编排会话，每一轮之后用 `provider` 与 `model` 在 `budget` 的预算下对它做摘要；
/// 为每次摘要打分。无论 `budget` 保留多少，只有用户的下一个请求不进入摘要。
/// 会话无法写入或最后无法重新加载时 panic。
pub async fn evaluate(provider: Arc<dyn Provider>, model: &str, budget: Config, dir: &Path) -> Evaluation {
    let path = dir.join("summaries.jsonl");
    let mut seed = crate::create_session_file(&path, header()).await.unwrap();
    seed.append_message(Message::user(TASK)).await.unwrap();
    drop(seed);
    let mut rounds = Vec::new();
    let mut facts = Vec::new();
    for n in 1..=ROUNDS {
        let mut seed = crate::open_session_file(&path).await.unwrap();
        for message in round(n) {
            seed.append_message(message).await.unwrap();
        }
        let sent_before = summary_requests(&seed).len();
        let mut agent_config = config(Arc::clone(&provider), vec![]);
        agent_config.model = model.into();
        let (runner, _) = RunnerSetup {
            session: seed.into(),
            compaction: Config {
                // 只有用户的下一个请求保持原样；摘要涵盖其余内容。
                keep_recent_bytes: 1,
                ..budget
            },
            ..RunnerSetup::new(agent_config)
        }
        .build()
        .await;

        let report = runner.compact().await.unwrap();

        let transcript = &runner.transcript();
        let request_bytes = match summary_requests(transcript).get(sent_before) {
            Some(id) => input_bytes(transcript, id),
            None => 0,
        };
        let summary = transcript.entries().iter().rev().find_map(|entry| match entry {
            Entry::Compaction(done) => Some(done),
            _ => None,
        });
        facts = summary.map_or_else(Vec::new, |done| {
            done.summary.facts.iter().map(|fact| fact.text.clone()).collect()
        });
        rounds.push(RoundScore {
            outcome: report.outcome,
            error: report.error,
            request_bytes,
            usage: report.usage,
            facts: facts.len(),
            expected: PLANTED.iter().filter(|fact| fact.holds_after(n)).count(),
            kept: PLANTED
                .iter()
                .filter(|fact| fact.holds_after(n) && facts.iter().any(|text| fact.stated_in(text)))
                .count(),
            stale: PLANTED.iter().filter(|fact| fact.stale_in(n, &facts)).count(),
            old_values: PLANTED.iter().filter(|fact| fact.old_value_in(n, &facts)).count(),
        });
    }
    // 会话（包括模型的回答）重新加载时通过所有检查。
    crate::read_session_file(&path).unwrap();
    Evaluation { rounds, facts }
}

/// `transcript` 中记录的摘要请求的 ID，从旧到新排列。
fn summary_requests(transcript: &Transcript) -> Vec<&str> {
    transcript
        .entries()
        .iter()
        .filter_map(|entry| match entry {
            Entry::RequestStarted(started) if matches!(started.source, RequestSource::Summary { .. }) => {
                Some(started.id.as_str())
            }
            _ => None,
        })
        .collect()
}

/// 摘要请求输入的字节数，像审计那样从会话重建。
fn input_bytes(transcript: &Transcript, request_id: &str) -> usize {
    let (_, request) = transcript.replay_request(request_id).unwrap();
    match &request.messages[..] {
        [Message::System(_), Message::User(UserMessage { content, .. })] => content.len(),
        other => panic!("a summary request holds its instructions and its input, not {other:?}"),
    }
}
