use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Result, bail};
use async_trait::async_trait;
use nyanyabot_proto::{CommandMatch, Descriptor, HandleResult, StructuredError};
use serde_json::Value;
use tokio::sync::RwLock;

/// Host-side view of a loaded plugin (RPC-backed).
#[async_trait]
pub trait Plugin: Send + Sync {
    async fn descriptor(&self) -> Result<Descriptor, StructuredError>;
    async fn configure(&self, config: Value) -> Result<(), StructuredError>;
    async fn invoke(
        &self,
        method: &str,
        params: Value,
        caller_plugin_id: &str,
    ) -> Result<Value, StructuredError>;
    async fn handle(
        &self,
        listener_id: &str,
        event_raw: Value,
        match_data: Option<CommandMatch>,
        trace_id: &str,
    ) -> Result<HandleResult, StructuredError>;
    async fn status(&self) -> Result<String, StructuredError>;
    async fn shutdown(&self) -> Result<(), StructuredError>;
}

#[derive(Clone)]
struct Entry {
    plugin: Arc<dyn Plugin>,
    descriptor: Descriptor,
}

#[derive(Default)]
pub struct Manager {
    inner: RwLock<HashMap<String, Entry>>,
}

impl Manager {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: RwLock::new(HashMap::new()),
        })
    }

    pub async fn register(&self, plugin: Arc<dyn Plugin>, descriptor: Descriptor) -> Result<()> {
        if descriptor.plugin_id.trim().is_empty() {
            bail!("plugin_id is empty");
        }
        let mut map = self.inner.write().await;
        if map.contains_key(&descriptor.plugin_id) {
            bail!("plugin already registered: {}", descriptor.plugin_id);
        }
        map.insert(descriptor.plugin_id.clone(), Entry { plugin, descriptor });
        Ok(())
    }

    pub async fn unregister(&self, plugin_id: &str) -> Option<Arc<dyn Plugin>> {
        self.inner.write().await.remove(plugin_id).map(|e| e.plugin)
    }

    pub async fn get(&self, plugin_id: &str) -> Option<(Arc<dyn Plugin>, Descriptor)> {
        self.inner
            .read()
            .await
            .get(plugin_id)
            .map(|e| (e.plugin.clone(), e.descriptor.clone()))
    }

    pub async fn update_descriptor(&self, plugin_id: &str, descriptor: Descriptor) {
        if let Some(entry) = self.inner.write().await.get_mut(plugin_id) {
            entry.descriptor = descriptor;
        }
    }

    pub async fn list(&self) -> Vec<Descriptor> {
        let mut out: Vec<_> = self
            .inner
            .read()
            .await
            .values()
            .map(|e| e.descriptor.clone())
            .collect();
        out.sort_by(|a, b| a.plugin_id.cmp(&b.plugin_id));
        out
    }

    pub async fn entries(&self) -> Vec<(String, Descriptor, Arc<dyn Plugin>)> {
        self.inner
            .read()
            .await
            .iter()
            .map(|(id, e)| (id.clone(), e.descriptor.clone(), e.plugin.clone()))
            .collect()
    }

    pub async fn plugin_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.inner.read().await.keys().cloned().collect();
        ids.sort();
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nyanyabot_proto::Descriptor;

    struct Dummy;
    #[async_trait]
    impl Plugin for Dummy {
        async fn descriptor(&self) -> Result<Descriptor, StructuredError> {
            Ok(Descriptor {
                plugin_id: "t".into(),
                name: "t".into(),
                version: "0".into(),
                author: "a".into(),
                description: "d".into(),
                ..Default::default()
            })
        }
        async fn configure(&self, _: Value) -> Result<(), StructuredError> {
            Ok(())
        }
        async fn invoke(&self, _: &str, _: Value, _: &str) -> Result<Value, StructuredError> {
            Ok(Value::Null)
        }
        async fn handle(
            &self,
            _: &str,
            _: Value,
            _: Option<CommandMatch>,
            _: &str,
        ) -> Result<HandleResult, StructuredError> {
            Ok(HandleResult::default())
        }
        async fn status(&self) -> Result<String, StructuredError> {
            Ok("OK".into())
        }
        async fn shutdown(&self) -> Result<(), StructuredError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn register_list() {
        let m = Manager::new();
        let d = Descriptor {
            plugin_id: "a".into(),
            name: "A".into(),
            version: "1".into(),
            author: "x".into(),
            description: "y".into(),
            ..Default::default()
        };
        m.register(Arc::new(Dummy), d).await.unwrap();
        assert_eq!(m.list().await.len(), 1);
    }

    fn desc(id: &str) -> Descriptor {
        Descriptor {
            plugin_id: id.into(),
            name: id.to_uppercase(),
            version: "1".into(),
            author: "x".into(),
            description: "y".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn empty_manager_is_empty_across_all_views() {
        // 四个视图（list / entries / plugin_ids / get）都必须为空且 panic-free。
        // get 用不存在的键查询是热路径（每次事件都会查），不能炸。
        let m = Manager::new();
        assert!(m.list().await.is_empty());
        assert!(m.entries().await.is_empty());
        assert!(m.plugin_ids().await.is_empty());
        assert!(m.get("nope").await.is_none());
        assert!(m.unregister("nope").await.is_none());
        // update_descriptor 对未知 id 必须静默无操作：既不能 panic 也不能插入
        m.update_descriptor("nope", desc("nope")).await;
        assert!(m.list().await.is_empty(), "未知 id 的 update 不得创建条目");
    }

    #[tokio::test]
    async fn manager_default_behaves_like_new() {
        // Manager 同时提供 new()（返回 Arc）与 #[derive(Default)]，
        // 两处入口的初值必须一致，否则用 Default 构造的宿主会带着脏表启动。
        let m = Manager::default();
        assert!(m.plugin_ids().await.is_empty());
        m.register(Arc::new(Dummy), desc("z"))
            .await
            .expect("default 构造的表可注册");
        assert_eq!(m.plugin_ids().await, vec!["z".to_string()]);
    }

    #[tokio::test]
    async fn blank_plugin_id_is_refused() {
        // 注册前的 trim().is_empty() 守卫：空串与纯空白都不能进表
        let m = Manager::new();
        let err = m
            .register(Arc::new(Dummy), desc(""))
            .await
            .expect_err("空 plugin_id 必须被拒");
        assert_eq!(err.to_string(), "plugin_id is empty");

        m.register(Arc::new(Dummy), desc("   "))
            .await
            .expect_err("纯空白 plugin_id 同样必须被拒");
        assert!(m.list().await.is_empty(), "被拒的注册不得留下任何痕迹");
    }

    #[tokio::test]
    async fn plugin_id_is_used_verbatim_as_key_without_trimming() {
        // 契约（按实现锁定）：守卫只判 trim().is_empty()，但**写入时用的是未 trim 的原值**。
        // 因此 " sp " 以 " sp " 为键存在，按 "sp" 查是查不到的。
        // 这里刻意不做「顺手规范化」，因为 plugin_id 是兼容性契约的一部分
        // （见 AGENTS.md：plugin IDs 必须保持兼容）。
        let m = Manager::new();
        m.register(Arc::new(Dummy), desc(" sp "))
            .await
            .expect("注册");
        assert!(m.get("sp").await.is_none(), "未 trim 的键不能靠去空格命中");
        assert!(m.get(" sp ").await.is_some(), "键必须是原样字符串");
        assert_eq!(m.plugin_ids().await, vec![" sp ".to_string()]);
    }

    #[tokio::test]
    async fn duplicate_registration_is_rejected_and_keeps_original() {
        let m = Manager::new();
        let first = Arc::new(Dummy);
        m.register(first.clone(), desc("dup"))
            .await
            .expect("首次注册");

        let err = m
            .register(Arc::new(Dummy), desc("dup"))
            .await
            .expect_err("重复 plugin_id 必须被拒");
        assert!(
            err.to_string().contains("dup"),
            "错误信息要带上冲突的 plugin_id 便于排查，实际：{err}"
        );

        // 关键：失败的注册绝不能覆盖已有条目，否则已加载插件的句柄会被悄悄替换
        assert_eq!(m.list().await.len(), 1);
        let (got, _) = m.get("dup").await.expect("原条目应仍在");
        let first_dyn: Arc<dyn Plugin> = first;
        assert!(
            Arc::ptr_eq(&got, &first_dyn),
            "重复注册失败后必须仍持有首次注册的实例"
        );
    }

    #[tokio::test]
    async fn unregister_returns_handle_and_allows_re_register() {
        let m = Manager::new();
        let p: Arc<dyn Plugin> = Arc::new(Dummy);
        m.register(p.clone(), desc("tmp")).await.expect("注册");

        let back = m.unregister("tmp").await.expect("注销应返回原句柄");
        assert!(Arc::ptr_eq(&back, &p), "unregister 必须把原实例交还调用方");
        assert!(m.get("tmp").await.is_none(), "注销后查不到");
        assert!(m.list().await.is_empty());

        // 再注销同一个 id 返回 None（幂等）
        assert!(m.unregister("tmp").await.is_none());

        // 注销后同 id 可以再注册——这是插件热重载（restart）的前提
        m.register(Arc::new(Dummy), desc("tmp"))
            .await
            .expect("注销后应可重新注册");
        assert_eq!(m.list().await.len(), 1);
    }

    #[tokio::test]
    async fn get_returns_a_defensive_copy_of_descriptor() {
        let m = Manager::new();
        m.register(Arc::new(Dummy), desc("c")).await.expect("注册");

        let (plugin, mut d) = m.get("c").await.expect("get");
        d.name = "MUTATED".into();
        // 表里存的必须是副本，外部拿到手改不动
        let (_, stored) = m.get("c").await.expect("再查");
        assert_eq!(stored.name, "C", "get 返回的 Descriptor 必须是副本");
        // 句柄仍然可用（trait object 没被 move 掉）
        assert_eq!(plugin.status().await.expect("status"), "OK");
    }

    #[tokio::test]
    async fn update_descriptor_replaces_in_place() {
        let m = Manager::new();
        let p: Arc<dyn Plugin> = Arc::new(Dummy);
        m.register(p.clone(), desc("u")).await.expect("注册");
        m.update_descriptor(
            "u",
            Descriptor {
                version: "2.0".into(),
                ..desc("u")
            },
        )
        .await;

        let (_, d) = m.get("u").await.expect("get");
        assert_eq!(d.version, "2.0", "描述符应被就地替换");
        assert_eq!(m.list().await.len(), 1, "update 不得增加条目");
        // 插件实例不受影响：只换元数据，不重启插件
        let (still, _) = m.get("u").await.expect("get");
        assert!(
            Arc::ptr_eq(&still, &p),
            "update_descriptor 不得替换插件句柄"
        );
    }

    #[tokio::test]
    async fn list_and_plugin_ids_are_sorted_by_id() {
        // 两个视图都要排序：WebUI 直接展示顺序，HashMap 的随机序会让列表跳变
        let m = Manager::new();
        for id in ["zeta", "alpha", "Mid", "beta"] {
            m.register(Arc::new(Dummy), desc(id)).await.expect("注册");
        }
        let ids: Vec<String> = m.list().await.into_iter().map(|d| d.plugin_id).collect();
        assert_eq!(
            ids,
            vec!["Mid", "alpha", "beta", "zeta"],
            "list 必须按 plugin_id 字节序（大写在前）稳定排序"
        );
        assert_eq!(m.plugin_ids().await, ids, "plugin_ids 与 list 顺序必须一致");
    }

    #[tokio::test]
    async fn entries_exposes_key_descriptor_and_instance() {
        let m = Manager::new();
        let p: Arc<dyn Plugin> = Arc::new(Dummy);
        m.register(p.clone(), desc("e1")).await.expect("注册");

        let ents = m.entries().await;
        assert_eq!(ents.len(), 1);
        let (id, d, plugin) = &ents[0];
        assert_eq!(id, "e1", "返回的 key 必须就是 plugin_id");
        assert_eq!(d, &desc("e1"), "descriptor 内容必须与注册时一致");
        assert!(
            Arc::ptr_eq(plugin, &p),
            "entries 必须交出同一个实例，否则调用方会绕过已加载的插件"
        );
    }

    #[tokio::test]
    async fn entries_also_hands_out_copies_not_the_stored_descriptor() {
        // `get()` 有防御性拷贝（另有一条测试钉着），`entries()` 走的是同一套
        // `.clone()`。entries 是 WebUI/状态面板的取数路径，若哪天改成直接交出
        // `&Descriptor`，展示层就能改写注册表。
        let m = Manager::new();
        m.register(Arc::new(Dummy), desc("cp")).await.expect("注册");
        {
            let mut ents = m.entries().await;
            ents[0].1.name = "MUTATED".into();
        }
        let (_, stored) = m.get("cp").await.expect("get");
        assert_eq!(stored.name, "CP", "改 entries 的副本不得影响表内数据");
        assert_eq!(m.entries().await[0].1.name, "CP", "再取一次必须仍是原值");
    }

    #[tokio::test]
    async fn entries_covers_exactly_the_registered_set_though_it_is_unsorted() {
        // list() 与 plugin_ids() 都排过序；`entries()` 是唯一**没有**排序保证的
        // 视图（直接 `.iter()` HashMap）。所以这里只能锁「集合相等」，
        // 并明确写下：需要顺序的调用方必须自己 sort，或者改用 list()。
        let m = Manager::new();
        for id in ["zeta", "alpha", "Mid", "beta", "0"] {
            m.register(Arc::new(Dummy), desc(id)).await.expect("注册");
        }
        let mut via_entries: Vec<String> =
            m.entries().await.into_iter().map(|(id, _, _)| id).collect();
        let mut via_ids = m.plugin_ids().await;
        via_entries.sort();
        via_ids.sort();
        assert_eq!(via_entries, via_ids, "两个视图必须描述同一个集合");
        assert_eq!(
            via_entries,
            vec!["0", "Mid", "alpha", "beta", "zeta"],
            "entries 不得漏项或多项"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn eight_concurrent_registrations_of_one_id_yield_exactly_one_entry() {
        // `register` 在**同一次写锁持有期**内完成 contains_key + insert。
        // 若有人把它拆成 `if get(id).await.is_some() { bail } ; insert(...)`，
        // 两次并发注册就会都通过检查，后写的那份会**悄悄替换掉已加载插件的句柄**
        // ——表现为插件莫名重启或旧实例仍在收事件。
        // 用多线程 runtime + spawn 制造真实交错；断言的是「任何交错下都必须成立」
        // 的后件，因此这条不是靠时序赌运气。
        const RACERS: usize = 8;
        let m = Manager::new();
        let mut handles = Vec::new();
        let mut plugins: Vec<Arc<dyn Plugin>> = Vec::new();
        for i in 0..RACERS {
            let m = Arc::clone(&m);
            let p: Arc<dyn Plugin> = Arc::new(Dummy);
            plugins.push(Arc::clone(&p));
            handles.push(tokio::spawn(async move {
                // version 当作身份标记，用来辨认到底是哪一次注册留了下来
                let d = Descriptor {
                    version: format!("v{i}"),
                    ..desc("race")
                };
                m.register(p, d).await.map(|_| i)
            }));
        }

        let mut winners: Vec<usize> = Vec::new();
        let mut losers = 0usize;
        for h in handles {
            match h.await.expect("任务不应 panic") {
                Ok(i) => winners.push(i),
                Err(err) => {
                    assert_eq!(
                        err.to_string(),
                        "plugin already registered: race",
                        "败者要拿到点名冲突 id 的错误，而不是泛泛的失败"
                    );
                    losers += 1;
                }
            }
        }
        assert_eq!(winners.len(), 1, "{RACERS} 次并发注册必须恰好一个成功");
        assert_eq!(losers, RACERS - 1);
        assert_eq!(m.list().await.len(), 1, "表里不得出现第二条");

        let (stored, d) = m.get("race").await.expect("获胜条目必须可寻址");
        let winner = winners[0];
        assert_eq!(
            d.version,
            format!("v{winner}"),
            "留下的描述符必须来自获胜那次注册，败者不得覆盖"
        );
        assert!(
            Arc::ptr_eq(&stored, &plugins[winner]),
            "句柄必须与获胜者一致：描述符是 A 而句柄是 B 就是撕裂写"
        );
    }

    #[tokio::test]
    async fn update_descriptor_does_not_rekey_the_map_when_the_id_differs() {
        // 现状（按实现锁定）：`update_descriptor` 按 key 找到条目后**整份替换**
        // Descriptor，却不校验新 descriptor.plugin_id 是否还等于这个 key。
        // 于是表里会出现 key="u" / plugin_id="other" 的错配条目，三个视图互相矛盾：
        //   list()        → 展示 "other"
        //   plugin_ids()  → 仍是 "u"
        //   get("other")  → None（照展示出来的 id 去调用直接查无此人）
        // 而调用方正是插件自己（configure 后回报新描述符），一个笔误就永久留下
        // 一条「看得见、调不动、还用 key 才能删」的条目。
        // 见交付报告：需要生产码补一道 id 一致性校验；本测试先钉住后果。
        let m = Manager::new();
        m.register(Arc::new(Dummy), desc("u")).await.expect("注册");
        m.update_descriptor("u", desc("other")).await;

        let listed: Vec<String> = m.list().await.into_iter().map(|d| d.plugin_id).collect();
        assert_eq!(
            listed,
            vec!["other".to_string()],
            "list 展示的是描述符里的新 id"
        );
        assert_eq!(
            m.plugin_ids().await,
            vec!["u".to_string()],
            "plugin_ids 用的是 map 的 key，与 list 矛盾"
        );
        assert!(
            m.get("other").await.is_none(),
            "按 WebUI 显示出来的 id 反而取不到插件"
        );
        let (_, stored) = m.get("u").await.expect("按 key 仍能取到");
        assert_eq!(stored.plugin_id, "other", "取到的描述符与 key 已经错配");
        assert!(
            m.unregister("other").await.is_none(),
            "用展示出来的 id 注销不掉——这条只能靠 key 清走"
        );
        assert!(m.unregister("u").await.is_some());
    }

    #[tokio::test]
    async fn unregistering_one_plugin_never_disturbs_the_others() {
        // 爆炸半径：unregister 走的是 `remove(key)`，但真正危险的重构版本会
        // 「先 rebuild 整张表再换进去」。这里锁住同表另一只插件的可见性与身份。
        let m = Manager::new();
        let keep: Arc<dyn Plugin> = Arc::new(Dummy);
        let doomed: Arc<dyn Plugin> = Arc::new(Dummy);
        m.register(Arc::clone(&keep), desc("a"))
            .await
            .expect("注册 a");
        m.register(Arc::clone(&doomed), desc("b"))
            .await
            .expect("注册 b");

        let back = m.unregister("b").await.expect("注销应返回原句柄");
        assert!(Arc::ptr_eq(&back, &doomed), "交还的必须是被注销的那个实例");
        assert_eq!(m.plugin_ids().await, vec!["a".to_string()], "只剩 a");

        let (a, d) = m.get("a").await.expect("a 必须仍可寻址");
        assert!(Arc::ptr_eq(&a, &keep), "a 的句柄不得被换成新实例");
        assert_eq!(d.plugin_id, "a");
    }

    #[tokio::test]
    async fn a_handle_handed_back_by_unregister_is_still_callable() {
        // 热重载流程是 unregister → shutdown() → drop。若交回来的只是个断开的壳，
        // 插件永远收不到关停通知，子进程/句柄就泄漏在宿主的生命周期之外。
        let m = Manager::new();
        let p: Arc<dyn Plugin> = Arc::new(Dummy);
        m.register(Arc::clone(&p), desc("hot")).await.expect("注册");
        let back = m.unregister("hot").await.expect("注销应返回句柄");
        assert_eq!(
            back.status().await.expect("注销后仍可查询状态"),
            "OK",
            "句柄必须还能正常 RPC"
        );
        back.shutdown().await.expect("关停必须可调用");
        assert!(Arc::ptr_eq(&back, &p), "交还的必须还是同一个实例");
        assert!(m.list().await.is_empty(), "注销不得留下残影");
    }

    #[tokio::test]
    async fn two_managers_do_not_share_one_registry() {
        // 现在隔离靠的是「表挂在实例字段上」。若有人为了做全局插件表把它换成
        // `static`/`OnceLock`，第二个 Manager 会直接看到第一个的插件——
        // 测试用两只 Manager 互查对方断言不可见。
        let a = Manager::new();
        let b = Manager::new();
        a.register(Arc::new(Dummy), desc("only-a"))
            .await
            .expect("a 注册");
        assert_eq!(
            b.plugin_ids().await,
            Vec::<String>::new(),
            "b 不得看到 a 的插件"
        );
        assert!(b.get("only-a").await.is_none());

        b.register(Arc::new(Dummy), desc("only-b"))
            .await
            .expect("b 注册");
        assert_eq!(a.plugin_ids().await, vec!["only-a".to_string()]);
        assert_eq!(b.plugin_ids().await, vec!["only-b".to_string()]);
    }
}
