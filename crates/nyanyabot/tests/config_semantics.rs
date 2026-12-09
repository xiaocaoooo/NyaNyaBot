//! 配置层**访问控制与开关语义**的集成测试（`config::AppConfig` / `AccessControl` / `Store`）。
//!
//! 为什么单独成文件：`tests/config_access.rs` 里原本**只有一个 smoke 测试**，
//! 而这组 API 决定了「谁能用机器人」「哪个命令被关掉」「配置存不存得下来」——
//! 判错一个是安全事故，判错另一个是运维事故。它们的语义还有一批**反直觉的不对称**
//! （插件总开关默认关、单条命令开关默认开；白名单优先级高于黑名单；
//! 私聊 group_id=0 时整段群规则被跳过），只能靠断言钉住。

use std::collections::HashMap;

use nyanyabot::config::{
    AccessControl, AppConfig, BotAccessConfig, DEFAULT_MESSAGE_PREFIX, DEFAULT_REVERSE_WS_LISTEN,
    PluginControl, Store,
};

// ---------------------------------------------------------------------------
// BotAccessConfig：机器人级准入
// ---------------------------------------------------------------------------

/// **白名单优先于黑名单**：同一个 id 同时出现在两张表时按放行处理。
/// 这条优先级是刻意设计（管理员误把已放行的号又拉黑时不应静默失效），改反了会静默拒服务。
#[test]
fn bot_whitelist_wins_over_blacklist() {
    let cfg = BotAccessConfig {
        whitelist_bots: vec![10001],
        blacklist_bots: vec![10001],
        ..Default::default()
    };
    assert!(cfg.allowed(10001), "白名单先判，命中即放行");
}

#[test]
fn bot_blacklist_denies_and_default_policy_decides_the_rest() {
    let cfg = BotAccessConfig {
        blacklist_bots: vec![20002],
        ..Default::default()
    };
    assert!(!cfg.allowed(20002));
    assert!(cfg.allowed(30003), "两张表都不在 + 默认策略非 deny → 放行");

    let deny = BotAccessConfig {
        default_policy: "deny".into(),
        ..Default::default()
    };
    assert!(
        !deny.allowed(30003),
        "default_policy=deny 时未列名的机器人一律拒绝"
    );

    // 只有 "deny" 才收紧：其它任意值（含拼错的 "Denied"）按放行
    let typo = BotAccessConfig {
        default_policy: "Denied".into(),
        ..Default::default()
    };
    assert!(
        typo.allowed(1),
        "非 \"deny\" 字面量一律按放行，判据是 != \"deny\""
    );
}

// ---------------------------------------------------------------------------
// AccessControl：用户/群准入（消息路由的第一道闸）
// ---------------------------------------------------------------------------

#[test]
fn empty_access_control_admits_everything() {
    let ac = AccessControl::default();
    assert!(ac.is_empty());
    assert!(ac.allowed(1, 20001));
    assert!(ac.allowed(999, 0), "私聊（group_id=0）在空规则下同样放行");
}

/// 白名单命中**优先级最高**，即使用户同时躺在黑名单里。
#[test]
fn user_whitelist_beats_user_blacklist() {
    let ac = AccessControl {
        whitelist_users: vec![42],
        blacklist_users: vec![42],
        ..Default::default()
    };
    assert!(
        ac.allowed(42, 0),
        "白名单先判：命中即放行，不再看黑名单（否则等于管理员无法救回误封）"
    );
}

/// 只要**任一白名单非空**，就切进「白名单模式」：谁都没命中 → 一律拒。
/// 这条最容易写错成「没命中就放行」，那会让白名单形同虚设。
#[test]
fn non_empty_whitelist_switches_to_deny_by_default() {
    let ac = AccessControl {
        whitelist_users: vec![111],
        ..Default::default()
    };
    assert!(ac.allowed(111, 20001));
    assert!(!ac.allowed(222, 20001), "白名单模式下未列名用户必须被拒");
    assert!(!ac.allowed(222, 0), "私聊也一样拒绝");
}

/// `group_id = 0`（私聊）时**整段群规则被跳过**——包括群黑名单。
/// 若实现不判 `group_id > 0`，被封的群 id 0 会把所有私聊一起拒掉。
#[test]
fn private_chat_group_id_zero_skips_all_group_rules() {
    let ac = AccessControl {
        blacklist_groups: vec![0],
        ..Default::default()
    };
    assert!(
        ac.allowed(42, 0),
        "group_id=0 不得落进群黑名单判定，否则私聊全军覆没"
    );

    let ac2 = AccessControl {
        whitelist_groups: vec![70001],
        ..Default::default()
    };
    // ⚠️ 真实语义（易踩）：只要 `whitelist_groups` 非空就进入白名单模式，
    // 而私聊 group_id=0 永远无法命中群白名单 → **所有私聊被连带封锁**。
    // 换句话说「只放开某几个群」的配法，实际会顺手关掉全部私聊。
    assert!(ac2.allowed(42, 70001), "在白名单群内正常放行");
    assert!(
        !ac2.allowed(42, 0),
        "私聊在群白名单模式下必须被拒：末尾的「任一白名单非空且未命中→拒」对 group_id=0 同样生效"
    );
    assert!(!ac2.allowed(42, 70002), "非白名单群同样拒绝");
}

#[test]
fn group_rules_apply_after_user_rules() {
    let ac = AccessControl {
        blacklist_users: vec![77],
        blacklist_groups: vec![20001],
        ..Default::default()
    };
    assert!(!ac.allowed(77, 30003), "用户黑名单先命中");
    assert!(!ac.allowed(88, 20001), "用户不命中时再看群黑名单");
    assert!(
        ac.allowed(88, 30003),
        "两张名单都不命中 → 放行（无白名单时默认允许）"
    );
}

#[test]
fn group_whitelist_admits_a_non_whitelisted_user() {
    let ac = AccessControl {
        whitelist_groups: vec![20001],
        ..Default::default()
    };
    assert!(
        ac.allowed(555, 20001),
        "群在白名单内即放行，不需要用户也在白名单"
    );
    assert!(!ac.allowed(555, 20002), "群不在白名单 → 白名单模式拒绝");
}

#[test]
fn is_empty_requires_all_four_lists_empty() {
    let mut ac = AccessControl::default();
    assert!(ac.is_empty());
    ac.blacklist_groups = vec![1];
    assert!(!ac.is_empty(), "四个名单任一非空都算已配置");
}

// ---------------------------------------------------------------------------
// 插件开关：Go 对齐的不对称默认值
// ---------------------------------------------------------------------------

/// **总开关默认关**：没有 control、或 enabled=None，都按禁用处理
/// （对齐 Go 的 IsPluginEnabled）。这跟下面「单条监听器默认开」是**刻意的不对称**。
#[test]
fn plugin_master_switch_defaults_to_disabled() {
    let mut cfg = AppConfig::default();
    assert!(
        !cfg.is_plugin_enabled("external.echo"),
        "完全没有 control → 禁用"
    );

    cfg.plugin_controls
        .insert("external.a".into(), PluginControl::default());
    assert!(
        !cfg.is_plugin_enabled("external.a"),
        "有 control 但 enabled=None → 仍禁用（默认关）"
    );

    cfg.plugin_controls.insert(
        "external.b".into(),
        PluginControl {
            enabled: Some(true),
            ..Default::default()
        },
    );
    assert!(cfg.is_plugin_enabled("external.b"));

    cfg.plugin_controls.insert(
        "external.c".into(),
        PluginControl {
            enabled: Some(false),
            ..Default::default()
        },
    );
    assert!(!cfg.is_plugin_enabled("external.c"));
}

/// 插件 id 会 trim；空/纯空白 id 必须直接判禁用（不能让 `""` 命中某条 control）。
#[test]
fn plugin_id_is_trimmed_and_blank_is_disabled() {
    let mut cfg = AppConfig::default();
    cfg.plugin_controls.insert(
        "external.echo".into(),
        PluginControl {
            enabled: Some(true),
            ..Default::default()
        },
    );
    assert!(
        cfg.is_plugin_enabled("  external.echo  "),
        "两侧空白要 trim"
    );
    assert!(!cfg.is_plugin_enabled(""));
    assert!(!cfg.is_plugin_enabled("   "));
}

/// 单条命令/事件/cron 的开关**默认开**：插件未知、监听器未知都返回 true。
/// 判反会让所有插件在没显式配置时彻底失聪。
#[test]
fn listener_switches_default_to_enabled() {
    let mut cfg = AppConfig::default();
    for (name, on) in [
        ("command", cfg.is_command_enabled("nope", "l1")),
        ("event", cfg.is_event_enabled("nope", "l1")),
        ("cron", cfg.is_cron_enabled("nope", "l1")),
    ] {
        assert!(on, "{name} 在插件没有 control 时必须默认开");
    }

    cfg.plugin_controls.insert(
        "external.echo".into(),
        PluginControl {
            disabled_commands: vec!["cmd.off".into()],
            disabled_events: vec!["evt.off".into()],
            disabled_crons: vec!["cron.off".into()],
            ..Default::default()
        },
    );
    assert!(!cfg.is_command_enabled("external.echo", "cmd.off"));
    assert!(
        cfg.is_command_enabled("external.echo", "cmd.on"),
        "只关列出的那条"
    );
    assert!(!cfg.is_event_enabled("external.echo", "evt.off"));
    assert!(cfg.is_event_enabled("external.echo", "evt.on"));
    assert!(!cfg.is_cron_enabled("external.echo", "cron.off"));
    assert!(cfg.is_cron_enabled("external.echo", "cron.on"));
}

#[test]
fn message_dedup_defaults_to_on() {
    let mut cfg = AppConfig {
        message_dedup: None,
        ..Default::default()
    };
    assert!(
        cfg.is_message_dedup_enabled(),
        "未配置时默认开启去重（对齐 Go）"
    );
    cfg.message_dedup = Some(true);
    assert!(cfg.is_message_dedup_enabled());
    cfg.message_dedup = Some(false);
    assert!(!cfg.is_message_dedup_enabled());
}

/// 文档契约：**只有 global_access 真正生效**，插件级 access 仅存给 WebUI 展示。
/// 有人「顺手实现」插件级名单就会改变线上放行结果，所以钉住。
#[test]
fn is_allowed_enforces_only_global_access() {
    let mut cfg = AppConfig {
        global_access: AccessControl {
            blacklist_users: vec![666],
            ..Default::default()
        },
        ..Default::default()
    };
    cfg.plugin_controls.insert(
        "external.echo".into(),
        PluginControl {
            // 插件级名单故意把 111 拉黑：**应当不生效**（只存给 WebUI 展示）。
            // 若哪天有人「顺手实现」了插件级名单，这条会立刻变红。
            access: AccessControl {
                blacklist_users: vec![111],
                ..Default::default()
            },
            ..Default::default()
        },
    );

    // 同一 (user, group) 下，插件/监听器/是否命令都不影响结论
    for (pid, lid, is_cmd) in [
        ("external.echo", "l1", true),
        ("external.echo", "l1", false),
        ("whatever", "other", true),
    ] {
        assert!(
            !cfg.is_allowed(pid, lid, is_cmd, 666, 20001),
            "被 global 黑名单封的用户 666 在任何插件/监听器组合下都该拒绝"
        );
    }
    assert!(cfg.is_allowed("external.echo", "l1", true, 111, 20001));
}

// ---------------------------------------------------------------------------
// command_overrides：global 规则 + 监听器专属规则的拼接顺序
// ---------------------------------------------------------------------------

#[test]
fn command_overrides_are_empty_without_control() {
    let cfg = AppConfig::default();
    assert!(cfg.command_overrides("nope", "l1").is_empty());
}

fn rule(p: &str, r: &str) -> nyanyabot::util::overrides::OverrideRule {
    // config 模块内部再导出的是私有路径，公开路径在 util::overrides
    nyanyabot::util::overrides::OverrideRule {
        pattern: p.into(),
        replacement: r.into(),
    }
}

/// `global` 段必须排在最前，再拼监听器专属段——`apply_overrides` 是**首条命中即返回**，
/// 顺序反了就变成监听器规则永远压过全局规则。
#[test]
fn command_overrides_put_global_before_listener_specific() {
    let ctrl = PluginControl {
        command_overrides: HashMap::from([
            (
                "global".to_string(),
                vec![rule(r"^/g ", "/global-rewritten ")],
            ),
            ("cmd.echo".to_string(), vec![rule(r"^/e ", "/echo ")]),
        ]),
        ..Default::default()
    };
    let cfg = AppConfig {
        plugin_controls: HashMap::from([("external.echo".to_string(), ctrl)]),
        ..Default::default()
    };

    let out = cfg.command_overrides("external.echo", "cmd.echo");
    assert_eq!(out.len(), 2, "两段都要拼进来");
    assert_eq!(out[0].pattern, "^/g ", "global 必须在第一位");
    assert_eq!(out[1].pattern, "^/e ", "监听器专属段接在后面");

    // listener_id 本身就是 "global" 时不得重复拼一遍
    let only_global = cfg.command_overrides("external.echo", "global");
    assert_eq!(
        only_global.len(),
        1,
        "listener_id==global 时只能取 global 段一次，不能重复"
    );

    // 未知监听器只拿到 global 段
    let unknown = cfg.command_overrides("external.echo", "no.such.listener");
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].pattern, "^/g ");
}

// ---------------------------------------------------------------------------
// effective_command_prefix：插件级前缀覆盖宿主级
// ---------------------------------------------------------------------------

#[test]
fn effective_command_prefix_prefers_per_plugin_override() {
    let mut cfg = AppConfig {
        message_prefix: r"^/(?P<content>.+)$".into(),
        ..Default::default()
    };
    assert_eq!(
        cfg.effective_command_prefix("unknown.plugin"),
        r"^/(?P<content>.+)$",
        "没有 control 时回落宿主级 message_prefix"
    );

    cfg.plugin_controls.insert(
        "external.a".into(),
        PluginControl {
            command_prefix: "!cmd".into(),
            ..Default::default()
        },
    );
    assert_eq!(cfg.effective_command_prefix("external.a"), "!cmd");

    // 纯空白的前缀视同未设置，必须回落（否则命令永远匹配不上）
    cfg.plugin_controls.insert(
        "external.b".into(),
        PluginControl {
            command_prefix: "   ".into(),
            ..Default::default()
        },
    );
    assert_eq!(
        cfg.effective_command_prefix("external.b"),
        r"^/(?P<content>.+)$",
        "空白前缀要 trim 后判空并回落"
    );
}

// ---------------------------------------------------------------------------
// PluginControl::is_empty：WebUI 与「有没有真的配过」的判据
// ---------------------------------------------------------------------------

#[test]
fn plugin_control_is_empty_covers_every_field() {
    assert!(PluginControl::default().is_empty());
    assert!(
        PluginControl {
            sleep_timeout: Some(0),
            ..Default::default()
        }
        .is_empty(),
        "sleep_timeout=Some(0) 语义等同「用全局值」，仍算空"
    );

    for (name, c) in [
        (
            "enabled",
            PluginControl {
                enabled: Some(true),
                ..Default::default()
            },
        ),
        (
            "disabled_commands",
            PluginControl {
                disabled_commands: vec!["x".into()],
                ..Default::default()
            },
        ),
        (
            "command_prefix",
            PluginControl {
                command_prefix: "!".into(),
                ..Default::default()
            },
        ),
        (
            "enable_sleep",
            PluginControl {
                enable_sleep: Some(false),
                ..Default::default()
            },
        ),
        (
            "sleep_timeout",
            PluginControl {
                sleep_timeout: Some(5),
                ..Default::default()
            },
        ),
        (
            "env",
            PluginControl {
                env: HashMap::from([("K".to_string(), "V".to_string())]),
                ..Default::default()
            },
        ),
    ] {
        assert!(!c.is_empty(), "设置了 {name} 之后不该再算空 control");
    }
}

// ---------------------------------------------------------------------------
// Store：落盘、默认值补齐、坏文件、原子写
// ---------------------------------------------------------------------------

#[test]
fn store_rejects_empty_data_dir() {
    assert!(
        Store::new("").is_err(),
        "空 dataDir 必须报错，否则配置会写到进程工作目录根去"
    );
}

#[test]
fn store_creates_missing_data_dir() {
    let tmp = tempfile::tempdir().expect("临时目录");
    let deep = tmp.path().join("data").join("nested");
    let store = Store::new(&deep).expect("应能创建多级目录");
    assert!(deep.is_dir(), "Store::new 要顺带把 data 目录建出来");
    let _ = store;
}

/// 首次启动（无配置文件）：落盘一份带默认值的配置，且补齐的关键项必须可预期——
/// 这些值直接决定「装完能不能连上」「WebUI 能不能进」。
#[test]
fn first_launch_writes_config_with_expected_defaults() {
    let tmp = tempfile::tempdir().expect("临时目录");
    let store = Store::new(tmp.path()).expect("store");
    let cfg = store
        .load_or_create_default()
        .expect("首次加载应生成默认配置");

    assert_eq!(cfg.onebot.reverse_ws.listen_addr, DEFAULT_REVERSE_WS_LISTEN);
    assert_eq!(cfg.webui.listen_addr, "0.0.0.0:3000");
    assert_eq!(cfg.message_prefix, DEFAULT_MESSAGE_PREFIX);
    assert_eq!(cfg.dedup.ttl_seconds, 3600);
    assert_eq!(cfg.dedup.backend, "memory");
    assert_eq!(
        cfg.global_sleep_timeout, 60,
        "睡眠超时必须补正数，0 会让插件立刻休眠"
    );
    assert!(
        !cfg.webui.password.trim().is_empty(),
        "WebUI 密码为空时必须自动生成，否则后台裸奔"
    );

    let path = tmp.path().join("config.json");
    assert!(
        path.is_file(),
        "load_or_create_default 要把配置真的写进磁盘"
    );
    // 内存视图与磁盘一致
    assert_eq!(store.get().message_prefix, cfg.message_prefix);
}

/// 配置文件损坏时必须**明确报错**并带上路径，不能静默回落到默认配置——
/// 后者会让用户以为自己的配置「莫名失效」，且悄悄把坏文件覆盖掉。
#[test]
fn corrupt_config_file_is_reported_not_silently_replaced() {
    let tmp = tempfile::tempdir().expect("临时目录");
    let path = tmp.path().join("config.json");
    std::fs::write(&path, b"{ this is not json").expect("写入坏配置");

    let store = Store::new(tmp.path()).expect("store");
    let err = store.load_or_create_default().expect_err("坏配置必须报错");
    let msg = err.to_string();
    assert!(
        msg.contains("config.json"),
        "错误信息要指出是哪个文件解析失败，实际：{msg}"
    );
    assert!(
        std::fs::read_to_string(&path)
            .expect("文件仍在")
            .contains("not json"),
        "解析失败不得覆盖用户原始文件（否则坏配置连手动修的机会都没有）"
    );
}

/// `update` 必须：写盘 + 刷新内存视图 + 重新补齐默认值，三者缺一不可。
#[test]
fn update_persists_and_reapplies_defaults() {
    let tmp = tempfile::tempdir().expect("临时目录");
    let store = Store::new(tmp.path()).expect("store");
    store.load_or_create_default().expect("先生成配置");

    let updated = store
        .update(|c| {
            c.message_dedup = Some(false);
            c.plugin_controls.insert(
                "external.echo".into(),
                PluginControl {
                    enabled: Some(true),
                    ..Default::default()
                },
            );
        })
        .expect("update 应成功");
    assert_eq!(updated.message_dedup, Some(false));
    assert!(
        store.get().is_plugin_enabled("external.echo"),
        "内存视图要立刻生效"
    );

    // 换一个 Store 实例重新读同一目录：证明真的落盘了，而不只是改了内存
    let reopened = Store::new(tmp.path()).expect("reopen store");
    let reloaded = reopened.load_or_create_default().expect("重载");
    assert_eq!(reloaded.message_dedup, Some(false));
    assert!(reloaded.is_plugin_enabled("external.echo"));
}

/// 把关键项改回空值，`update` 里的 `ensure_defaults` 要重新补齐——
/// 否则 WebUI 存一个空 listen_addr 进去，下次启动就连不上。
#[test]
fn update_refills_blanked_critical_fields() {
    let tmp = tempfile::tempdir().expect("临时目录");
    let store = Store::new(tmp.path()).expect("store");
    store.load_or_create_default().expect("先建配置");

    let after = store
        .update(|c| {
            c.message_prefix = "   ".into();
            c.onebot.reverse_ws.listen_addr = "".into();
            c.global_sleep_timeout = 0;
        })
        .expect("update");
    assert_eq!(
        after.message_prefix, DEFAULT_MESSAGE_PREFIX,
        "空白 message_prefix 要补回默认"
    );
    assert_eq!(
        after.onebot.reverse_ws.listen_addr,
        DEFAULT_REVERSE_WS_LISTEN
    );
    assert_eq!(after.global_sleep_timeout, 60, "非正的睡眠超时要补回 60");
}

/// 落盘走 `tmp + rename` 原子替换：结束后不应留下 `.json.tmp` 残骸。
#[test]
fn save_is_atomic_and_leaves_no_temp_file() {
    let tmp = tempfile::tempdir().expect("临时目录");
    let store = Store::new(tmp.path()).expect("store");
    store.load_or_create_default().expect("建配置");
    store
        .update(|c| c.global_sleep_timeout = 120)
        .expect("update");

    let leftover = tmp.path().join("config.json.tmp");
    assert!(
        !leftover.exists(),
        "原子写完成后必须不留 .json.tmp（残留说明 rename 前就崩了或实现写错）"
    );
    assert!(tmp.path().join("config.json").is_file());
}
