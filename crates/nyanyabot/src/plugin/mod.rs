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
}
