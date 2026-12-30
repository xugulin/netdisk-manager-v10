//! Mega 文件树：`a:"f"` 全量拉取 → 解密节点密钥/属性 → 本地维护逻辑路径。
//!
//! Mega 没有「按路径」的目录接口：`f` 一次返回全树（`h` 节点 handle、`p` 父 handle、
//! `t` 类型：0=文件 1=目录 2=根(云盘) 3=收件箱 4=回收站；`h` 之外 `k` 为
//! `owner:wrapKey`、`a` 为 `MEGA{...}` 加密属性）。本模块把全树缓存起来，按
//! 逻辑路径（`/` 根、`/a/b`）逐级匹配子节点，**不把 handle 当路径**。
//!
//! 变更操作（新建目录 / 重命名 / 移动 / 复制 / 删除）走 Mega 的 `p` / `a` / `m` / `d`
//! 动作，成功后让缓存失效并按需重新拉取。

use crate::crypto;
use crate::MegaDrive;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wp_core::model::{OpReport, RecycleEntry, RemoteEntry};
use wp_core::{Error, Result};

/// 文件树缓存 TTL：短，避免用户网页端操作后本地长时间看不到。
pub const TREE_TTL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct Node {
    pub h: String,
    pub p: String,
    /// 0=文件 1=目录 2=云盘根 3=收件箱 4=回收站
    pub t: u8,
    pub size: u64,
    pub ts: Option<i64>,
    pub name: String,
    /// 解包后的原始节点密钥（目录 16 字节 / 文件 32 字节）；无法解密时为 None。
    pub raw_key: Option<Vec<u8>>,
    /// 解密后的属性 JSON（至少含 `n`）；无法解密为空对象。
    pub attrs: Value,
}

impl Node {
    pub fn is_dir(&self) -> bool {
        self.t != 0
    }
}

#[derive(Debug, Clone)]
pub struct Tree {
    pub nodes: HashMap<String, Node>,
    pub children: HashMap<String, Vec<String>>,
    pub root: String,
    pub inbox: String,
    pub rubbish: String,
    pub fetched_at: Instant,
}

/// 归一化逻辑路径：保证以 `/` 开头、无重复斜杠、无尾部斜杠（根为 `/`）。
/// 拒绝 `..` 与 `.` 段（避免越出根）。
pub fn normalize_path(path: &str) -> Result<String> {
    let raw = path.trim();
    if raw.is_empty() || raw == "/" {
        return Ok("/".into());
    }
    let mut parts: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return Err(Error::other(format!(
                "非法路径（不允许 . / .. 段）：{path}"
            )));
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return Ok("/".into());
    }
    Ok(format!("/{}", parts.join("/")))
}

/// 拆分逻辑路径为各级名称（根返回空）。
pub fn split_path(path: &str) -> Result<Vec<String>> {
    let n = normalize_path(path)?;
    if n == "/" {
        return Ok(Vec::new());
    }
    Ok(n.trim_start_matches('/').split('/').map(|s| s.to_string()).collect())
}

/// 拼接父目录与名称。
pub fn join_path(parent: &str, name: &str) -> String {
    if parent == "/" || parent.is_empty() {
        format!("/{name}")
    } else {
        format!("{}/{}", parent.trim_end_matches('/'), name)
    }
}

/// 父目录逻辑路径（根与顶层返回 `/`）。
pub fn parent_path(path: &str) -> String {
    let n = normalize_path(path).unwrap_or_else(|_| "/".into());
    if n == "/" {
        return "/".into();
    }
    match n.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => n[..i].to_string(),
    }
}

fn now_ms() -> String {
    chrono::Utc::now().timestamp_millis().to_string()
}

/// 变更后的落定等待：Mega 的 `f` 全树在写入（新建/移动/复制/删除）后可能有短暂延迟，
/// 等一小会儿再作废缓存，避免紧接着的 list/stat 读到旧树。
/// （真机实测：`a:"p"` 后立刻 `a:"f"` 偶发缺新节点，~0.3s 后稳定。）
pub async fn settle(drive: &MegaDrive) {
    tokio::time::sleep(Duration::from_millis(320)).await;
    invalidate(drive);
}

/// 反复刷新直到 `pred` 成立（最多 `tries` 次，间隔 300ms）；仍不成立返回最后一次的树。
pub async fn refresh_until<F>(drive: &MegaDrive, mut pred: F, tries: usize) -> Result<Arc<Tree>>
where
    F: FnMut(&Tree) -> bool,
{
    let mut last = refresh(drive).await?;
    for _ in 1..tries.max(1) {
        if pred(&last) {
            return Ok(last);
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        last = refresh(drive).await?;
    }
    if pred(&last) {
        return Ok(last);
    }
    Ok(last)
}

/// 作废文件树缓存（下一次访问重新拉取）。
pub fn invalidate(drive: &MegaDrive) {
    let mut c = drive.tree.lock().unwrap_or_else(|e| e.into_inner());
    *c = None;
}

/// 取文件树（未过期用缓存）。
pub async fn tree(drive: &MegaDrive, force: bool) -> Result<Arc<Tree>> {
    if !force {
        let cached = {
            let c = drive.tree.lock().unwrap_or_else(|e| e.into_inner());
            c.clone()
        };
        if let Some(t) = cached {
            if t.fetched_at.elapsed() < TREE_TTL {
                return Ok(t);
            }
        }
    }
    refresh(drive).await
}

/// 强制重新拉取并解密全树。
pub async fn refresh(drive: &MegaDrive) -> Result<Arc<Tree>> {
    let session = drive.api.snapshot();
    if !session.is_valid() {
        return Err(Error::auth("Mega 未登录：请使用内置浏览器登录"));
    }
    let master = session.master_key.clone();
    let me = session.user_handle.clone();
    let resp = drive.api.request(json!({"a": "f", "c": 1, "r": 1})).await?;
    let arr = resp
        .get("f")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::server(0, "Mega 文件树响应缺少 f 字段"))?;
    // 先探测是否有 RSA 包装的长密钥；有则懒加载并解析私钥（失败不阻塞，节点标为无法解密）。
    let needs_rsa = arr.iter().any(|n| {
        n.get("k")
            .and_then(Value::as_str)
            .map(|k| crypto::parse_node_k_spec(k).1.len() >= 44)
            .unwrap_or(false)
    });
    let rsa_key = if needs_rsa {
        match drive.api.privk_raw().await {
            Some(raw) => crate::rsa::decode_privk(&raw).ok(),
            None => None,
        }
    } else {
        None
    };
    let mut nodes: HashMap<String, Node> = HashMap::with_capacity(arr.len());
    let mut root = String::new();
    let mut inbox = String::new();
    let mut rubbish = String::new();
    for n in arr {
        let h = n.get("h").and_then(Value::as_str).unwrap_or("").to_string();
        if h.is_empty() {
            continue;
        }
        let p = n.get("p").and_then(Value::as_str).unwrap_or("").to_string();
        let t = n.get("t").and_then(Value::as_u64).unwrap_or(0) as u8;
        let size = n.get("s").and_then(Value::as_u64).unwrap_or(0);
        let ts = n.get("ts").and_then(Value::as_i64);
        let k_str = n.get("k").and_then(Value::as_str).unwrap_or("");
        let a_str = n.get("a").and_then(Value::as_str).unwrap_or("");
        let mut raw_key: Option<Vec<u8>> = None;
        let mut name;
        let mut attrs = Value::Object(serde_json::Map::new());
        // 根/收件箱/回收站没有 k/a（未加密的系统节点）
        if k_str.is_empty() {
            name = match t {
                2 => "/".to_string(),
                3 => "收件箱".to_string(),
                4 => "回收站".to_string(),
                _ => format!("(未命名:{h})"),
            };
        } else {
            let (owner, keypart) = crypto::parse_node_k_spec(k_str);
            let own = owner.is_none() || me.is_empty() || owner == Some(me.as_str());
            let key_res: std::result::Result<Vec<u8>, String> = if keypart.len() >= 44 {
                if let Some(rk) = &rsa_key {
                    crate::rsa::decrypt_node_key_with(rk, keypart, t != 0)
                } else if let Some(raw) = drive.api.privk_raw().await {
                    crate::rsa::decrypt_node_key(keypart, &raw, t != 0)
                } else {
                    Err("缺少 RSA 私钥".into())
                }
            } else if own {
                crypto::unwrap_node_key(&master, k_str)
            } else {
                Err("共享节点密钥（非本账号包装）暂不支持".into())
            };
            raw_key = key_res.ok();
            name = format!("(无法解密:{h})");
            if let Some(rk) = &raw_key {
                if !a_str.is_empty() {
                    match crypto::decrypt_attr(a_str, rk) {
                        Ok((nm, json)) => {
                            name = nm;
                            attrs = json;
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        if t == 2 && root.is_empty() {
            root = h.clone();
        } else if t == 3 && inbox.is_empty() {
            inbox = h.clone();
        } else if t == 4 && rubbish.is_empty() {
            rubbish = h.clone();
        }
        if name.is_empty() {
            name = format!("(未命名:{h})");
        }
        nodes.insert(
            h.clone(),
            Node {
                h,
                p,
                t,
                size,
                ts,
                name,
                raw_key,
                attrs,
            },
        );
    }
    if root.is_empty() {
        return Err(Error::server(0, "Mega 文件树缺少云盘根节点（t=2）"));
    }
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for n in nodes.values() {
        if !n.p.is_empty() {
            children.entry(n.p.clone()).or_default().push(n.h.clone());
        }
    }
    for list in children.values_mut() {
        list.sort_by(|a, b| {
            let da = nodes.get(a).map(|n| n.is_dir()).unwrap_or(false);
            let db = nodes.get(b).map(|n| n.is_dir()).unwrap_or(false);
            db.cmp(&da).then_with(|| {
                nodes
                    .get(a)
                    .map(|n| n.name.to_lowercase())
                    .cmp(&nodes.get(b).map(|n| n.name.to_lowercase()))
            })
        });
    }
    let t = Tree {
        nodes,
        children,
        root,
        inbox,
        rubbish,
        fetched_at: Instant::now(),
    };
    let arc = Arc::new(t);
    {
        let mut c = drive.tree.lock().unwrap_or_else(|e| e.into_inner());
        *c = Some(arc.clone());
    }
    Ok(arc)
}

/// 沿父链构造逻辑路径（根为 `/`）。
pub fn build_path(tree: &Tree, h: &str) -> String {
    if h == tree.root {
        return "/".into();
    }
    let mut names: Vec<String> = Vec::new();
    let mut cur = h.to_string();
    for _ in 0..64 {
        let Some(n) = tree.nodes.get(&cur) else {
            break;
        };
        if cur == tree.root {
            break;
        }
        names.push(n.name.clone());
        if n.p.is_empty() {
            break;
        }
        cur = n.p.clone();
    }
    names.reverse();
    if names.is_empty() {
        "/".into()
    } else {
        format!("/{}", names.join("/"))
    }
}

/// 节点 → 统一 `RemoteEntry`。
pub fn entry_for(tree: &Tree, h: &str) -> Result<RemoteEntry> {
    let n = tree
        .nodes
        .get(h)
        .ok_or_else(|| Error::not_found(format!("Mega 节点不存在：{h}")))?;
    let path = build_path(tree, h);
    let is_dir = n.is_dir();
    let modified = n
        .attrs
        .get("t")
        .and_then(Value::as_i64)
        .or(n.ts);
    Ok(RemoteEntry {
        id: n.h.clone(),
        name: if h == tree.root {
            "/".to_string()
        } else {
            n.name.clone()
        },
        path,
        is_dir,
        size: if is_dir { 0 } else { n.size },
        modified,
        created: n.ts,
        thumbnail: None,
        raw: None,
    })
}

/// 在给定父节点下按名称找子节点 handle。
fn child_by_name(tree: &Tree, parent: &str, name: &str) -> Option<String> {
    tree.children.get(parent).and_then(|cs| {
        cs.iter()
            .find(|h| tree.nodes.get(*h).map(|n| n.name == name).unwrap_or(false))
            .cloned()
    })
}

/// 逻辑路径 → 节点 handle。
pub fn resolve_handle(tree: &Tree, path: &str) -> Result<String> {
    let comps = split_path(path)?;
    let mut cur = tree.root.clone();
    let mut walked = String::new();
    let total = comps.len();
    for (idx, comp) in comps.into_iter().enumerate() {
        let Some(next) = child_by_name(tree, &cur, &comp) else {
            return Err(Error::not_found(format!(
                "Mega 路径不存在：{}（在 {} 下找不到「{}」）",
                normalize_path(path)?,
                if walked.is_empty() { "/" } else { &walked },
                comp
            )));
        };
        let is_dir = tree.nodes.get(&next).map(|n| n.is_dir()).unwrap_or(false);
        walked = join_path(&walked, &comp);
        let last = idx + 1 == total;
        if !is_dir && !last {
            return Err(Error::not_found(format!(
                "Mega 路径不存在：{walked} 是文件，不能继续进入其子路径"
            )));
        }
        cur = next;
    }
    Ok(cur)
}

/// `stat`：逻辑路径 → 节点条目。
pub async fn stat(drive: &MegaDrive, path: &str) -> Result<RemoteEntry> {
    let tree = tree(drive, false).await?;
    let h = resolve_handle(&tree, path)?;
    entry_for(&tree, &h)
}

/// `list`：列目录（目录优先、名称不区分大小写排序）。
pub async fn list(drive: &MegaDrive, path: &str) -> Result<Vec<RemoteEntry>> {
    let tree = tree(drive, false).await?;
    let h = resolve_handle(&tree, path)?;
    let n = tree
        .nodes
        .get(&h)
        .ok_or_else(|| Error::not_found(format!("Mega 节点不存在：{h}")))?;
    if !n.is_dir() {
        return Err(Error::other(format!(
            "Mega：{} 是文件，不能列出目录",
            normalize_path(path)?
        )));
    }
    let mut out = Vec::new();
    if let Some(cs) = tree.children.get(&h) {
        for c in cs {
            if let Ok(e) = entry_for(&tree, c) {
                out.push(e);
            }
        }
    }
    Ok(out)
}

/// 在 `parent` 下新建目录，返回新节点 handle。成功后作废缓存。
pub async fn create_folder(drive: &MegaDrive, parent: &str, name: &str) -> Result<String> {
    validate_name(name)?;
    let master = drive.api.snapshot().master_key;
    let mut key = vec![0u8; 16];
    use rand::RngCore;
    rand::thread_rng().fill_bytes(&mut key);
    let attr = crypto::encrypt_attr(name, &key).map_err(Error::other)?;
    let wrapped = crypto::wrap_node_key(&master, &key).map_err(Error::other)?;
    let req = json!({
        "a": "p",
        "t": parent,
        "n": [{"h": "xxxxxxxx", "t": 1, "a": attr, "k": wrapped}],
        "i": now_ms(),
    });
    let resp = drive.api.request(req).await?;
    invalidate(drive);
    let h = resp
        .get("f")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|n| n.get("h"))
        .and_then(Value::as_str)
        .ok_or_else(|| Error::server(0, format!("Mega 新建目录响应异常：{}", crate::api::snippet(&resp.to_string()))))?
        .to_string();
    Ok(h)
}

/// 确保目录存在（逐级创建），返回最终目录条目。
pub async fn ensure_dir(drive: &MegaDrive, path: &str) -> Result<RemoteEntry> {
    let comps = split_path(path)?;
    if comps.is_empty() {
        let tree = tree(drive, false).await?;
        return entry_for(&tree, &tree.root);
    }
    let mut cur = {
        let tree = tree(drive, false).await?;
        tree.root.clone()
    };
    let mut walked = String::new();
    for comp in comps {
        walked = join_path(&walked, &comp);
        let found = {
            let tree = tree(drive, false).await?;
            child_by_name(&tree, &cur, &comp)
        };
        match found {
            Some(h) => {
                let is_dir = {
                    let tree = tree(drive, false).await?;
                    tree.nodes.get(&h).map(|n| n.is_dir()).unwrap_or(false)
                };
                if !is_dir {
                    return Err(Error::other(format!(
                        "Mega：{walked} 已存在且是文件，无法作为目录使用"
                    )));
                }
                cur = h;
            }
            None => {
                cur = create_folder(drive, &cur, &comp).await?;
            }
        }
    }
    let h = cur.clone();
    let tree = refresh_until(drive, |t| t.nodes.contains_key(&h), 8).await?;
    entry_for(&tree, &cur)
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    let t = name.trim();
    if t.is_empty() {
        return Err(Error::other("Mega：名称不能为空"));
    }
    if t.contains('/') || t == "." || t == ".." {
        return Err(Error::other(format!("Mega：名称非法：{name}")));
    }
    if t.chars().count() > 255 {
        return Err(Error::other("Mega：名称过长"));
    }
    Ok(())
}

/// 重命名（保留原属性里的其它字段，只改 `n`）。
pub async fn rename(drive: &MegaDrive, path: &str, new_name: &str) -> Result<RemoteEntry> {
    let new_name = new_name.trim();
    validate_name(new_name)?;
    let tree = tree(drive, false).await?;
    let h = resolve_handle(&tree, path)?;
    let n = tree
        .nodes
        .get(&h)
        .ok_or_else(|| Error::not_found(format!("Mega 节点不存在：{h}")))?;
    let raw = n
        .raw_key
        .clone()
        .ok_or_else(|| Error::other(format!("Mega：{} 的密钥未知，无法重命名", n.name)))?;
    let mut attrs = n.attrs.clone();
    if !attrs.is_object() {
        attrs = json!({"n": n.name});
    }
    attrs["n"] = Value::String(new_name.to_string());
    let at = crypto::encrypt_attr_json(&attrs, &raw).map_err(Error::other)?;
    drive
        .api
        .request(json!({"a": "a", "n": h, "at": at}))
        .await?;
    settle(drive).await;
    let tree = refresh_until(drive, |t| t.nodes.contains_key(&h), 5).await?;
    entry_for(&tree, &h)
}

/// 删除（按 Mega 语义：不在回收站 → 移入回收站；已在回收站 → 彻底删除）。
pub async fn delete(drive: &MegaDrive, paths: &[String]) -> Result<OpReport> {
    let tree = tree(drive, false).await?;
    let mut rep = OpReport::default();
    let mut changed = false;
    for p in paths {
        let h = match resolve_handle(&tree, p) {
            Ok(h) => h,
            Err(e) => {
                rep.fail(format!("{p}：{e}"));
                continue;
            }
        };
        if h == tree.root {
            rep.fail("不能删除云盘根目录");
            continue;
        }
        let n = &tree.nodes[&h];
        let req = if n.p == tree.rubbish {
            json!({"a": "d", "n": h})
        } else {
            json!({"a": "m", "n": h, "t": tree.rubbish})
        };
        match drive.api.request(req).await {
            Ok(_) => {
                rep.success();
                changed = true;
            }
            Err(e) => rep.fail(format!("{}：{e}", n.name)),
        }
    }
    if changed {
        settle(drive).await;
    }
    Ok(rep)
}

/// 移动（`a:"m"` 逐节点；目标必须是目录）。
pub async fn move_entries(drive: &MegaDrive, paths: &[String], dest_dir: &str) -> Result<OpReport> {
    let tree = tree(drive, false).await?;
    let dest_h = resolve_handle(&tree, dest_dir)?;
    let dest_is_dir = tree.nodes.get(&dest_h).map(|n| n.is_dir()).unwrap_or(false);
    if !dest_is_dir {
        return Err(Error::other(format!("Mega：目标 {dest_dir} 不是目录")));
    }
    let mut rep = OpReport::default();
    let mut changed = false;
    for p in paths {
        let h = match resolve_handle(&tree, p) {
            Ok(h) => h,
            Err(e) => {
                rep.fail(format!("{p}：{e}"));
                continue;
            }
        };
        if h == tree.root {
            rep.fail("不能移动云盘根目录");
            continue;
        }
        if h == dest_h {
            rep.fail(format!("不能把 {p} 移动到它自己"));
            continue;
        }
        // 防止移动到自身子树
        let mut anc = dest_h.clone();
        let mut into_self = false;
        for _ in 0..64 {
            if anc == h {
                into_self = true;
                break;
            }
            match tree.nodes.get(&anc).map(|n| n.p.clone()) {
                Some(p) if !p.is_empty() => anc = p,
                _ => break,
            }
        }
        if into_self {
            rep.fail(format!("不能把 {p} 移动到它自己的子目录"));
            continue;
        }
        match drive
            .api
            .request(json!({"a": "m", "n": h, "t": dest_h}))
            .await
        {
            Ok(_) => {
                rep.success();
                changed = true;
            }
            Err(e) => rep.fail(format!("{}：{e}", tree.nodes[&h].name)),
        }
    }
    if changed {
        settle(drive).await;
    }
    Ok(rep)
}

/// 服务端复制（`a:"p", sm:1, v:3`）：文件复用原密钥与内容块，目录换新密钥。
///
/// 逆向事实：描述符为 `{h, t, a, k, p?}`——顶层不带 `p`，子节点带原父 handle；
/// 文件 `k` = 原文件密钥（主密钥包装），目录 `k` = 新随机 16 字节密钥（主密钥包装）；
/// 响应为空数组 `[[]]`，新 handle 需刷新树后按名称确认。
pub async fn copy_entries(drive: &MegaDrive, paths: &[String], dest_dir: &str) -> Result<OpReport> {
    let tree = tree(drive, false).await?;
    let dest_h = resolve_handle(&tree, dest_dir)?;
    if !tree.nodes.get(&dest_h).map(|n| n.is_dir()).unwrap_or(false) {
        return Err(Error::other(format!("Mega：目标 {dest_dir} 不是目录")));
    }
    let master = drive.api.snapshot().master_key;
    let mut rep = OpReport::default();
    let mut changed = false;
    for p in paths {
        let src_h = match resolve_handle(&tree, p) {
            Ok(h) => h,
            Err(e) => {
                rep.fail(format!("{p}：{e}"));
                continue;
            }
        };
        if src_h == tree.root {
            rep.fail("不能复制云盘根目录");
            continue;
        }
        // 收集子树（父先于子；BFS 顺序即可）
        let mut order: Vec<String> = vec![src_h.clone()];
        let mut i = 0;
        while i < order.len() {
            if let Some(cs) = tree.children.get(&order[i]) {
                order.extend(cs.iter().cloned());
            }
            i += 1;
        }
        let mut descs: Vec<Value> = Vec::with_capacity(order.len());
        let mut ok = true;
        for h in &order {
            let n = &tree.nodes[h];
            let raw_key: Vec<u8> = if n.is_dir() {
                let mut k = vec![0u8; 16];
                use rand::RngCore;
                rand::thread_rng().fill_bytes(&mut k);
                k
            } else {
                match &n.raw_key {
                    Some(k) => k.clone(),
                    None => {
                        rep.fail(format!("{}：密钥未知，无法复制", n.name));
                        ok = false;
                        break;
                    }
                }
            };
            let mut attrs = n.attrs.clone();
            if !attrs.is_object() {
                attrs = json!({"n": n.name});
            }
            attrs["n"] = Value::String(n.name.clone());
            let attr = crypto::encrypt_attr_json(&attrs, &raw_key).map_err(Error::other)?;
            let wrapped = crypto::wrap_node_key(&master, &raw_key).map_err(Error::other)?;
            let mut d = json!({"h": n.h, "t": n.t, "a": attr, "k": wrapped});
            if h != &src_h {
                d["p"] = Value::String(n.p.clone());
            }
            descs.push(d);
        }
        if !ok {
            continue;
        }
        let req = json!({
            "a": "p", "sm": 1, "v": 3, "t": dest_h, "n": descs, "i": now_ms()
        });
        match drive.api.request(req).await {
            Ok(_) => {
                rep.success();
                changed = true;
            }
            Err(e) => rep.fail(format!("{}：{e}", tree.nodes[&src_h].name)),
        }
    }
    if changed {
        settle(drive).await;
    }
    Ok(rep)
}

/// 回收站列表：回收站根节点（`t=4`）的子节点。
pub async fn recycle_list(drive: &MegaDrive) -> Result<Vec<RecycleEntry>> {
    let tree = tree(drive, true).await?;
    if tree.rubbish.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    if let Some(cs) = tree.children.get(&tree.rubbish) {
        for h in cs {
            let Some(n) = tree.nodes.get(h) else { continue };
            out.push(RecycleEntry {
                id: n.h.clone(),
                name: n.name.clone(),
                // 回收站条目已脱离原路径；原路径 Mega API 不返回
                path: String::new(),
                is_dir: n.is_dir(),
                size: if n.is_dir() { 0 } else { n.size },
                deleted_at: n.ts,
                original_path: String::new(),
            });
        }
    }
    // 最近删除的排前面
    out.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at));
    Ok(out)
}

/// 从回收站恢复（Mega：`a:"m"` 移到云盘根；网页端恢复原目录需要 `rr` 属性，API 未提供）。
pub async fn recycle_restore(drive: &MegaDrive, ids: &[String]) -> Result<OpReport> {
    let tree = tree(drive, false).await?;
    let mut rep = OpReport::default();
    let mut changed = false;
    for id in ids {
        let h = id.trim();
        if h.is_empty() {
            continue;
        }
        let Some(n) = tree.nodes.get(h) else {
            rep.fail(format!("回收站条目不存在：{h}"));
            continue;
        };
        if n.p != tree.rubbish {
            rep.fail(format!("{} 不在回收站中", n.name));
            continue;
        }
        match drive
            .api
            .request(json!({"a": "m", "n": h, "t": tree.root}))
            .await
        {
            Ok(_) => {
                rep.success();
                changed = true;
            }
            Err(e) => rep.fail(format!("{}：{e}", n.name)),
        }
    }
    if changed {
        settle(drive).await;
    }
    Ok(rep)
}

/// 彻底删除回收站条目（`a:"d"`）。
pub async fn recycle_delete(drive: &MegaDrive, ids: &[String]) -> Result<OpReport> {
    let tree = tree(drive, false).await?;
    let mut rep = OpReport::default();
    let mut changed = false;
    for id in ids {
        let h = id.trim();
        if h.is_empty() {
            continue;
        }
        let name = tree
            .nodes
            .get(h)
            .map(|n| n.name.clone())
            .unwrap_or_else(|| h.to_string());
        match drive.api.request(json!({"a": "d", "n": h})).await {
            Ok(_) => {
                rep.success();
                changed = true;
            }
            Err(e) => rep.fail(format!("{name}：{e}")),
        }
    }
    if changed {
        settle(drive).await;
    }
    Ok(rep)
}

/// 清空回收站（只删除回收站根下的条目；不会动用户其它文件）。
pub async fn recycle_clear(drive: &MegaDrive) -> Result<OpReport> {
    let tree = tree(drive, true).await?;
    if tree.rubbish.is_empty() {
        return Ok(OpReport::default());
    }
    let ids: Vec<String> = tree
        .children
        .get(&tree.rubbish)
        .cloned()
        .unwrap_or_default();
    if ids.is_empty() {
        return Ok(OpReport::default());
    }
    recycle_delete(drive, &ids).await
}

/// 搜索：Mega 网页端的搜索是「客户端在已解密全树上匹配」，没有独立搜索接口。
/// 本实现同样在本地全树上做名称子串匹配（不区分大小写）；`dir` 限定子树。
pub async fn search(drive: &MegaDrive, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
    let kw = keyword.trim();
    if kw.is_empty() {
        return Ok(Vec::new());
    }
    let kw_l = kw.to_lowercase();
    let tree = tree(drive, false).await?;
    let scope = if dir.trim().is_empty() || dir.trim() == "/" {
        None
    } else {
        Some(resolve_handle(&tree, dir)?)
    };
    let scope = match scope {
        Some(h) => {
            if !tree.nodes.get(&h).map(|n| n.is_dir()).unwrap_or(false) {
                return Err(Error::other(format!("Mega：搜索范围 {dir} 不是目录")));
            }
            Some(h)
        }
        None => None,
    };
    let mut out: Vec<RemoteEntry> = Vec::new();
    for n in tree.nodes.values() {
        if n.h == tree.root || n.h == tree.inbox || n.h == tree.rubbish {
            continue;
        }
        if !n.name.to_lowercase().contains(&kw_l) {
            continue;
        }
        let ok: bool;
        if let Some(scope_h) = &scope {
            // 是否在 scope 子树内
            let mut cur = n.h.clone();
            let mut hit = false;
            for _ in 0..64 {
                if &cur == scope_h {
                    hit = true;
                    break;
                }
                match tree.nodes.get(&cur).map(|x| x.p.clone()) {
                    Some(p) if !p.is_empty() => cur = p,
                    _ => break,
                }
            }
            ok = hit;
        } else {
            // 全盘范围：只包含云盘根可达的节点（排除回收站/收件箱子树）
            let mut cur = n.h.clone();
            let mut hit = false;
            for _ in 0..64 {
                if cur == tree.root {
                    hit = true;
                    break;
                }
                if cur == tree.rubbish || cur == tree.inbox {
                    break;
                }
                match tree.nodes.get(&cur).map(|x| x.p.clone()) {
                    Some(p) if !p.is_empty() => cur = p,
                    _ => break,
                }
            }
            ok = hit;
        }
        if ok {
            if let Ok(e) = entry_for(&tree, &n.h) {
                out.push(e);
            }
        }
    }
    out.sort_by(|a, b| a.path.to_lowercase().cmp(&b.path.to_lowercase()));
    Ok(out)
}

/// 写权限探测：建临时目录 → 移入回收站 → 彻底删除 → 确认消失（只动自己的探针）。
pub async fn write_probe(drive: &MegaDrive) -> Result<String> {
    let name = format!(".wp_probe_{}", wp_core::util::random_hex(8));
    let tree = tree(drive, false).await?;
    let root = tree.root.clone();
    let h = create_folder(drive, &root, &name).await?;
    let tree = refresh_until(drive, |t| t.nodes.contains_key(&h), 8).await?;
    if !tree.nodes.contains_key(&h) || tree.nodes[&h].name != name {
        return Err(Error::other("Mega 写权限探测失败：临时目录创建后未出现在文件树中"));
    }
    // 移入回收站
    drive
        .api
        .request(json!({"a": "m", "n": h, "t": tree.rubbish}))
        .await
        .map_err(|e| Error::other(format!("Mega 写权限探测失败：无法移入回收站：{e}")))?;
    settle(drive).await;
    // 彻底删除
    drive
        .api
        .request(json!({"a": "d", "n": h}))
        .await
        .map_err(|e| Error::other(format!("Mega 写权限探测失败：无法彻底删除探针：{e}")))?;
    settle(drive).await;
    let tree = refresh_until(drive, |t| !t.nodes.contains_key(&h), 8).await?;
    if tree.nodes.contains_key(&h) {
        return Err(Error::other(
            "Mega 写权限探测失败：探针已删除但仍在文件树中",
        ));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_path_rules() {
        assert_eq!(normalize_path("").unwrap(), "/");
        assert_eq!(normalize_path("/").unwrap(), "/");
        assert_eq!(normalize_path("//a//b/").unwrap(), "/a/b");
        assert_eq!(normalize_path("a/b").unwrap(), "/a/b");
        assert_eq!(normalize_path(" /a/b ").unwrap(), "/a/b");
        assert!(normalize_path("/a/../b").is_err());
        assert!(normalize_path("/a/./b").is_err());
        assert_eq!(normalize_path("/a b/中文 目录").unwrap(), "/a b/中文 目录");
    }

    #[test]
    fn split_and_join_path() {
        assert!(split_path("/").unwrap().is_empty());
        assert_eq!(split_path("/a/b/c").unwrap(), vec!["a", "b", "c"]);
        assert_eq!(join_path("/", "x"), "/x");
        assert_eq!(join_path("/a", "x"), "/a/x");
        assert_eq!(join_path("/a/", "x"), "/a/x");
        assert_eq!(parent_path("/a/b"), "/a");
        assert_eq!(parent_path("/a"), "/");
        assert_eq!(parent_path("/"), "/");
    }

    #[test]
    fn build_path_and_entry_for_tree() {
        let mut nodes = HashMap::new();
        let mk = |h: &str, p: &str, t: u8, name: &str, size: u64| Node {
            h: h.into(),
            p: p.into(),
            t,
            size,
            ts: Some(1700000000),
            name: name.into(),
            raw_key: None,
            attrs: json!({"n": name}),
        };
        nodes.insert("ROOT".into(), mk("ROOT", "", 2, "/", 0));
        nodes.insert("DIR1".into(), mk("DIR1", "ROOT", 1, "文档", 0));
        nodes.insert("F1".into(), mk("F1", "DIR1", 0, "a.txt", 12));
        nodes.insert("RUB".into(), mk("RUB", "", 4, "回收站", 0));
        let mut children = HashMap::new();
        children.insert("ROOT".to_string(), vec!["DIR1".to_string()]);
        children.insert("DIR1".to_string(), vec!["F1".to_string()]);
        let tree = Tree {
            nodes,
            children,
            root: "ROOT".into(),
            inbox: String::new(),
            rubbish: "RUB".into(),
            fetched_at: Instant::now(),
        };
        assert_eq!(build_path(&tree, "ROOT"), "/");
        assert_eq!(build_path(&tree, "DIR1"), "/文档");
        assert_eq!(build_path(&tree, "F1"), "/文档/a.txt");
        let e = entry_for(&tree, "F1").unwrap();
        assert_eq!(e.id, "F1");
        assert_eq!(e.name, "a.txt");
        assert_eq!(e.path, "/文档/a.txt");
        assert!(!e.is_dir);
        assert_eq!(e.size, 12);
        assert_eq!(e.modified, Some(1700000000));
        let root = entry_for(&tree, "ROOT").unwrap();
        assert_eq!(root.name, "/");
        assert!(root.is_dir);
    }

    #[test]
    fn resolve_handle_walks_tree_and_rejects_files() {
        let mut nodes = HashMap::new();
        let mk = |h: &str, p: &str, t: u8, name: &str| Node {
            h: h.into(),
            p: p.into(),
            t,
            size: 0,
            ts: None,
            name: name.into(),
            raw_key: None,
            attrs: json!({"n": name}),
        };
        nodes.insert("ROOT".into(), mk("ROOT", "", 2, "/"));
        nodes.insert("A".into(), mk("A", "ROOT", 1, "a"));
        nodes.insert("B".into(), mk("B", "A", 0, "b"));
        nodes.insert("C".into(), mk("C", "A", 1, "c"));
        let mut children = HashMap::new();
        children.insert("ROOT".to_string(), vec!["A".to_string()]);
        children.insert("A".to_string(), vec!["B".to_string(), "C".to_string()]);
        children.insert("C".to_string(), vec!["B".to_string()]);
        let tree = Tree {
            nodes,
            children,
            root: "ROOT".into(),
            inbox: String::new(),
            rubbish: String::new(),
            fetched_at: Instant::now(),
        };
        assert_eq!(resolve_handle(&tree, "/").unwrap(), "ROOT");
        assert_eq!(resolve_handle(&tree, "/a").unwrap(), "A");
        assert_eq!(resolve_handle(&tree, "a/c").unwrap(), "C");
        // 同名节点：优先第一个（目录优先排序由 f 构建时保证）
        assert_eq!(resolve_handle(&tree, "/a/b").unwrap(), "B");
        assert!(resolve_handle(&tree, "/a/missing").is_err());
        assert!(resolve_handle(&tree, "/a/b/sub").is_err());
        // 大小写敏感（Mega 名称区分大小写）
        assert!(resolve_handle(&tree, "/A").is_err());
    }

    #[test]
    fn validate_name_rules() {
        assert!(validate_name("ok.txt").is_ok());
        assert!(validate_name("中文 名字").is_ok());
        assert!(validate_name("").is_err());
        assert!(validate_name("   ").is_err());
        assert!(validate_name("a/b").is_err());
        assert!(validate_name("..").is_err());
        assert!(validate_name(&"x".repeat(256)).is_err());
    }

    #[test]
    fn path_cycle_guard_in_build_path() {
        let mut nodes = HashMap::new();
        nodes.insert(
            "ROOT".into(),
            Node {
                h: "ROOT".into(),
                p: String::new(),
                t: 2,
                size: 0,
                ts: None,
                name: "/".into(),
                raw_key: None,
                attrs: json!({}),
            },
        );
        // 环：X.p = Y, Y.p = X（异常数据不应死循环）
        nodes.insert(
            "X".into(),
            Node {
                h: "X".into(),
                p: "Y".into(),
                t: 1,
                size: 0,
                ts: None,
                name: "x".into(),
                raw_key: None,
                attrs: json!({"n": "x"}),
            },
        );
        nodes.insert(
            "Y".into(),
            Node {
                h: "Y".into(),
                p: "X".into(),
                t: 1,
                size: 0,
                ts: None,
                name: "y".into(),
                raw_key: None,
                attrs: json!({"n": "y"}),
            },
        );
        let tree = Tree {
            nodes,
            children: HashMap::new(),
            root: "ROOT".into(),
            inbox: String::new(),
            rubbish: String::new(),
            fetched_at: Instant::now(),
        };
        let p = build_path(&tree, "X");
        assert!(p.starts_with('/'));
        assert!(p.ends_with("/x"));
    }
}
