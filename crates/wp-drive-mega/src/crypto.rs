//! Mega 客户端侧加密原语（逆向自网页端 bundle，2026-12 版本 v7.12.0）。
//!
//! 关键事实（均已在真实账号上逐字节验证，见 `docs/Mega适配器.md`）：
//!
//! * 文本编码：所有 `base64` 字段都是 **base64url 无填充**（`-`/`_`，去掉 `=`）。
//! * 节点密钥（32 字节文件密钥 / 16 字节目录密钥）：节点 `k` 形如
//!   `<ownerHandle(11)>:<base64url(AES-ECB(masterKey, rawKey)[, /...])>`；
//!   用主密钥做 AES-ECB 解包（多块即逐块 ECB）。老/共享节点可能是 RSA 包装（`len > 44`）。
//! * 属性 `a`：`MEGA{...JSON...}` 零填充到 16 字节，用 **XOR 半密钥**做 AES-CBC（零 IV）加密。
//!   属性密钥 = `[k0^k4, k1^k5, k2^k6, k3^k7]`（目录 4 word 时后 4 个视为 0）。
//! * 文件内容：AES-CTR，密钥同样是 XOR 半密钥（16 字节）；初始计数块 =
//!   `k[4]||k[5]`（8 字节大端 nonce）后接 8 字节大端计数器（从 0 开始，按块 +1）。
//! * 上传完整性：每 1MB 明文一块，块 MAC = CBC-MAC（初始状态 `nonce||nonce`，逐块
//!   `S = AES(key, P ^ S)`，末块零填充）；最终 `condenseMacs` 对块 MAC 做
//!   `mac ^= chunk; mac = AES(key, mac)`；文件密钥后两个 word = `[m0^m1, m2^m3]`。
//! * 登录口令派生：
//!   - v1：`prepare_key`（65536 轮 AES-ECB，初值 `[0x93C467E3, 0x7DB0C7A4, 0xD1BE3F81, 0x0152CB56]`）
//!     → 16 字节 key；`uh = stringhash(email.toLowerCase(), AES(key))`（16384 轮，取 h0/h2）。
//!   - v2：`PBKDF2-HMAC-SHA512(password, salt, 100000, 32)`；前 16 字节为加密 key，
//!     后 16 字节 base64url 即 `uh`。
//! * 限流 402 Hashcash：`X-Hashcash: 1:<token>:<solution>`，见 [`hashcash_solve`]。

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::{Aes128, Aes256};
use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256, Sha512};

type HmacSha512 = Hmac<Sha512>;

/// base64url 编码（无填充）。
pub fn b64u_encode(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(data)
}

/// base64url 解码（容忍尾部 `=` 与标准 base64 字符）。
pub fn b64u_decode(s: &str) -> Result<Vec<u8>, String> {
    let t = s.trim();
    let t = t.replace('-', "+").replace('_', "/");
    let t = t.trim_end_matches('=');
    // 补足 padding 后统一走标准解码器（Mega 的 base64url 一律无填充；也容忍手抄标准 base64）
    let pad = (4 - t.len() % 4) % 4;
    let padded = format!("{t}{}", "=".repeat(pad));
    base64::engine::general_purpose::STANDARD
        .decode(padded)
        .map_err(|e| format!("base64 解码失败：{e}"))
}

/// 解析 base64url 字符串为 32 位大端 word 数组（Mega 的 a32 表示）。
pub fn a32_from_bytes(b: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity((b.len() + 3) / 4);
    let mut i = 0;
    while i < b.len() {
        let mut v = 0u32;
        for j in 0..4 {
            v = (v << 8) | *b.get(i + j).unwrap_or(&0) as u32;
        }
        out.push(v);
        i += 4;
    }
    out
}

/// 32 位大端 word 数组转字节（每 word 固定 4 字节）。
pub fn a32_to_bytes(words: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(words.len() * 4);
    for w in words {
        out.extend_from_slice(&w.to_be_bytes());
    }
    out
}

/// 选定的 AES 密钥（128/256 位）。
#[derive(Clone)]
pub struct AesKey {
    kind: AesKind,
}

#[derive(Clone)]
enum AesKind {
    K128(Aes128),
    K256(Aes256),
}

impl AesKey {
    pub fn new(key: &[u8]) -> Result<Self, String> {
        let kind = match key.len() {
            16 => AesKind::K128(Aes128::new_from_slice(key).map_err(|e| format!("AES key: {e}"))?),
            32 => AesKind::K256(Aes256::new_from_slice(key).map_err(|e| format!("AES key: {e}"))?),
            n => return Err(format!("AES 密钥长度不合法：{n}（需 16 或 32）")),
        };
        Ok(Self { kind })
    }

    fn encrypt_block(&self, b: &mut [u8; 16]) {
        let mut g = aes::cipher::generic_array::GenericArray::clone_from_slice(b);
        match &self.kind {
            AesKind::K128(c) => c.encrypt_block(&mut g),
            AesKind::K256(c) => c.encrypt_block(&mut g),
        }
        b.copy_from_slice(&g);
    }

    fn decrypt_block(&self, b: &mut [u8; 16]) {
        let mut g = aes::cipher::generic_array::GenericArray::clone_from_slice(b);
        match &self.kind {
            AesKind::K128(c) => c.decrypt_block(&mut g),
            AesKind::K256(c) => c.decrypt_block(&mut g),
        }
        b.copy_from_slice(&g);
    }
}

/// AES-ECB 加密（数据长度须为 16 的倍数；Mega 的密钥包装 / privk 解密都是 ECB 逐块）。
pub fn aes_ecb_encrypt(key: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() % 16 != 0 {
        return Err("ECB 数据长度必须是 16 的倍数".into());
    }
    let k = AesKey::new(key)?;
    let mut out = data.to_vec();
    for chunk in out.chunks_exact_mut(16) {
        let mut b = [0u8; 16];
        b.copy_from_slice(chunk);
        k.encrypt_block(&mut b);
        chunk.copy_from_slice(&b);
    }
    Ok(out)
}

/// AES-ECB 解密（逐块；Mega 的 `decrypt_key` 即此语义）。
pub fn aes_ecb_decrypt(key: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() % 16 != 0 {
        return Err("ECB 数据长度必须是 16 的倍数".into());
    }
    let k = AesKey::new(key)?;
    let mut out = data.to_vec();
    for chunk in out.chunks_exact_mut(16) {
        let mut b = [0u8; 16];
        b.copy_from_slice(chunk);
        k.decrypt_block(&mut b);
        chunk.copy_from_slice(&b);
    }
    Ok(out)
}

/// AES-CBC 加密（零 IV、无填充；调用方自行补零到 16 字节）。
pub fn aes_cbc_encrypt_zeroiv(key: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() % 16 != 0 {
        return Err("CBC 数据长度必须是 16 的倍数".into());
    }
    let k = AesKey::new(key)?;
    let mut out = Vec::with_capacity(data.len());
    let mut prev = [0u8; 16];
    for chunk in data.chunks_exact(16) {
        let mut b = [0u8; 16];
        for i in 0..16 {
            b[i] = chunk[i] ^ prev[i];
        }
        k.encrypt_block(&mut b);
        prev = b;
        out.extend_from_slice(&b);
    }
    Ok(out)
}

/// AES-CBC 解密（零 IV、无填充）。
pub fn aes_cbc_decrypt_zeroiv(key: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() % 16 != 0 {
        return Err("CBC 数据长度必须是 16 的倍数".into());
    }
    let k = AesKey::new(key)?;
    let mut out = Vec::with_capacity(data.len());
    let mut prev = [0u8; 16];
    for chunk in data.chunks_exact(16) {
        let mut b = [0u8; 16];
        b.copy_from_slice(chunk);
        let mut dec = b;
        k.decrypt_block(&mut dec);
        for i in 0..16 {
            dec[i] ^= prev[i];
        }
        prev = b;
        out.extend_from_slice(&dec);
    }
    Ok(out)
}

/// 有状态的 AES-CTR（Mega：初始块 `nonce8 || counter_be64`，计数器按块 +1）。
#[derive(Clone)]
pub struct CtrState {
    key: AesKey,
    nonce8: [u8; 8],
    counter: u64,
    ks: [u8; 16],
    pos: usize,
}

impl CtrState {
    pub fn new(key: &[u8], nonce8: &[u8], start_counter: u64) -> Result<Self, String> {
        if nonce8.len() != 8 {
            return Err("CTR nonce 必须为 8 字节".into());
        }
        let mut n = [0u8; 8];
        n.copy_from_slice(nonce8);
        Ok(Self {
            key: AesKey::new(key)?,
            nonce8: n,
            counter: start_counter,
            ks: [0u8; 16],
            pos: 16,
        })
    }

    fn next_block(&mut self) {
        let mut b = [0u8; 16];
        b[..8].copy_from_slice(&self.nonce8);
        b[8..].copy_from_slice(&self.counter.to_be_bytes());
        self.key.encrypt_block(&mut b);
        self.ks = b;
        self.counter = self.counter.wrapping_add(1);
        self.pos = 0;
    }

    /// 原位加/解密（CTR 对称）。
    pub fn apply(&mut self, data: &mut [u8]) {
        let mut i = 0;
        while i < data.len() {
            if self.pos == 16 {
                self.next_block();
            }
            let take = (16 - self.pos).min(data.len() - i);
            for j in 0..take {
                data[i + j] ^= self.ks[self.pos + j];
            }
            self.pos += take;
            i += take;
        }
    }
}

/// 一次性 CTR 加/解密（从 `start_counter` 开始）。
pub fn ctr_xor(key: &[u8], nonce8: &[u8], start_counter: u64, data: &[u8]) -> Result<Vec<u8>, String> {
    let mut st = CtrState::new(key, nonce8, start_counter)?;
    let mut out = data.to_vec();
    st.apply(&mut out);
    Ok(out)
}

/// 由节点原始密钥（16/32 字节）推出属性/内容密钥：XOR 两个 16 字节半区。
///
/// 目录密钥 16 字节时后半区视为全 0，等价于原样使用。
pub fn xor_half_key(raw_key: &[u8]) -> Result<[u8; 16], String> {
    if raw_key.len() != 16 && raw_key.len() != 32 {
        return Err(format!("节点密钥长度不合法：{}", raw_key.len()));
    }
    let mut words = [0u32; 8];
    for (i, w) in a32_from_bytes(raw_key).into_iter().enumerate() {
        words[i] = w;
    }
    let mut out = [0u8; 16];
    for i in 0..4 {
        let v = words[i] ^ words[i + 4];
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    Ok(out)
}

/// 文件内容密钥与 nonce（来自 32 字节节点密钥）。
pub fn content_key_nonce(raw_key: &[u8]) -> Result<([u8; 16], [u8; 8]), String> {
    if raw_key.len() != 32 {
        return Err(format!("文件密钥应为 32 字节，实际 {}", raw_key.len()));
    }
    let key = xor_half_key(raw_key)?;
    let mut nonce = [0u8; 8];
    nonce.copy_from_slice(&raw_key[16..24]);
    Ok((key, nonce))
}

/// 解析节点 `k` 字符串：`<ownerHandle>:<key1>[/<key2>...]`。
///
/// 返回 `(owner_handle, key1)`；无冒号时 owner 为空，整串作为 key1。
pub fn parse_node_k_spec(k: &str) -> (Option<&str>, &str) {
    let (owner, rest) = match k.find(':') {
        Some(i) if i == 11 => (Some(&k[..i]), &k[i + 1..]),
        _ => (None, k),
    };
    let key = rest.split('/').next().unwrap_or(rest);
    (owner, key)
}

/// 用主密钥解包节点密钥（短密钥：22/43 字符 base64url → 16/32 字节 AES-ECB 解包）。
pub fn unwrap_node_key(master_key: &[u8], k: &str) -> Result<Vec<u8>, String> {
    let (_owner, keypart) = parse_node_k_spec(k);
    if keypart.len() >= 44 {
        return Err("RSA".into());
    }
    let wrapped = b64u_decode(keypart)?;
    if wrapped.len() != 16 && wrapped.len() != 32 {
        return Err(format!("节点密钥长度异常：{}", wrapped.len()));
    }
    aes_ecb_decrypt(master_key, &wrapped)
}

/// 用主密钥包装节点密钥（AES-ECB 逐块），返回 base64url。
pub fn wrap_node_key(master_key: &[u8], raw_key: &[u8]) -> Result<String, String> {
    if raw_key.len() != 16 && raw_key.len() != 32 {
        return Err(format!("节点密钥长度异常：{}", raw_key.len()));
    }
    Ok(b64u_encode(&aes_ecb_encrypt(master_key, raw_key)?))
}

/// 属性明文格式：`MEGA{...}`；解密后去掉尾部 0 填充。
pub fn decrypt_attr(a_b64: &str, raw_key: &[u8]) -> Result<(String, serde_json::Value), String> {
    let akey = xor_half_key(raw_key)?;
    let ct = b64u_decode(a_b64)?;
    let mut pt = aes_cbc_decrypt_zeroiv(&akey, &ct)?;
    while pt.last() == Some(&0) {
        pt.pop();
    }
    if pt.len() < 5 || &pt[..5] != b"MEGA{" {
        return Err("属性解密失败（缺少 MEGA 标记）".into());
    }
    let text = std::str::from_utf8(&pt[4..]).map_err(|_| "属性不是 UTF-8".to_string())?;
    let json: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("属性 JSON 解析失败：{e}"))?;
    let name = json
        .get("n")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if name.is_empty() {
        return Err("属性缺少名称 n".into());
    }
    Ok((name, json))
}

/// 按 Mega 规则加密属性 JSON（`MEGA` 前缀 + 零填充 + AES-CBC 零 IV + base64url）。
pub fn encrypt_attr_json(attrs: &serde_json::Value, raw_key: &[u8]) -> Result<String, String> {
    let akey = xor_half_key(raw_key)?;
    let text = serde_json::to_string(attrs).map_err(|e| format!("属性 JSON 序列化失败：{e}"))?;
    let mut pt = Vec::with_capacity(4 + text.len() + 16);
    pt.extend_from_slice(b"MEGA");
    pt.extend_from_slice(text.as_bytes());
    let pad = (16 - pt.len() % 16) % 16;
    pt.resize(pt.len() + pad, 0);
    Ok(b64u_encode(&aes_cbc_encrypt_zeroiv(&akey, &pt)?))
}

/// 生成只含名称的新属性块。
pub fn encrypt_attr(name: &str, raw_key: &[u8]) -> Result<String, String> {
    let v = serde_json::json!({ "n": name });
    encrypt_attr_json(&v, raw_key)
}

/// PBKDF2-HMAC-SHA512。
pub fn pbkdf2_sha512(password: &[u8], salt: &[u8], iterations: u32, out_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(out_len);
    let mut block = 1u32;
    while out.len() < out_len {
        let mut mac = <HmacSha512 as Mac>::new_from_slice(password).expect("HMAC 密钥长度任意");
        mac.update(salt);
        mac.update(&block.to_be_bytes());
        let mut u = mac.finalize().into_bytes();
        let mut t = u.clone();
        for _ in 1..iterations {
            let mut mac = <HmacSha512 as Mac>::new_from_slice(password).expect("HMAC 密钥长度任意");
            mac.update(&u);
            u = mac.finalize().into_bytes();
            for i in 0..t.len() {
                t[i] ^= u[i];
            }
        }
        let take = (out_len - out.len()).min(t.len());
        out.extend_from_slice(&t[..take]);
        block = block.wrapping_add(1);
        if block == 0 {
            break;
        }
    }
    out
}

/// v1 口令 key 派生：`prepare_key(str_to_a32(password))`（65536 轮 AES-ECB）。
pub fn prepare_key_v1(password: &str) -> [u32; 4] {
    let bytes = password.as_bytes();
    let mut words: Vec<u32> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let mut v = 0u32;
        for j in 0..4 {
            v = (v << 8) | *bytes.get(i + j).unwrap_or(&0) as u32;
        }
        words.push(v);
        i += 4;
    }
    if words.is_empty() {
        words.push(0);
    }
    let mut aes_keys: Vec<AesKey> = Vec::new();
    let mut j = 0;
    while j < words.len() {
        let mut k = [0u8; 16];
        for n in 0..4 {
            let w = words.get(j + n).copied().unwrap_or(0);
            k[n * 4..n * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        aes_keys.push(AesKey::new(&k).expect("AES-128 key"));
        j += 4;
    }
    let mut pkey = [0x93C467E3u32, 0x7DB0C7A4, 0xD1BE3F81, 0x0152CB56];
    for _ in 0..65536u32 {
        for k in &aes_keys {
            let mut b = [0u8; 16];
            for n in 0..4 {
                b[n * 4..n * 4 + 4].copy_from_slice(&pkey[n].to_be_bytes());
            }
            k.encrypt_block(&mut b);
            for n in 0..4 {
                pkey[n] = u32::from_be_bytes([b[n * 4], b[n * 4 + 1], b[n * 4 + 2], b[n * 4 + 3]]);
            }
        }
    }
    pkey
}

/// v1 登录：`uh = stringhash(email.toLowerCase(), AES(key))`。
pub fn stringhash_v1(email_lower: &str, key_words: &[u32; 4]) -> String {
    let bytes = email_lower.as_bytes();
    let mut s32: Vec<u32> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let mut v = 0u32;
        for j in 0..4 {
            v = (v << 8) | *bytes.get(i + j).unwrap_or(&0) as u32;
        }
        s32.push(v);
        i += 4;
    }
    let mut h = [0u32; 4];
    for (idx, w) in s32.iter().enumerate() {
        h[idx & 3] ^= *w;
    }
    let mut key = [0u8; 16];
    for n in 0..4 {
        key[n * 4..n * 4 + 4].copy_from_slice(&key_words[n].to_be_bytes());
    }
    let aes = AesKey::new(&key).expect("AES-128 key");
    for _ in 0..16384u32 {
        let mut b = [0u8; 16];
        for n in 0..4 {
            b[n * 4..n * 4 + 4].copy_from_slice(&h[n].to_be_bytes());
        }
        aes.encrypt_block(&mut b);
        for n in 0..4 {
            h[n] = u32::from_be_bytes([b[n * 4], b[n * 4 + 1], b[n * 4 + 2], b[n * 4 + 3]]);
        }
    }
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&h[0].to_be_bytes());
    out[4..].copy_from_slice(&h[2].to_be_bytes());
    b64u_encode(&out)
}

/// 登录口令派生：返回 `(加密密钥, uh)`。
///
/// `version` 来自 `us0.v`；`v <= 1`（或没有 salt）走 v1，其余走 v2 PBKDF2。
pub fn derive_login(
    email: &str,
    password: &str,
    version: u32,
    salt_b64: Option<&str>,
) -> Result<(Vec<u8>, String), String> {
    let salt = match salt_b64 {
        Some(s) if !s.trim().is_empty() => Some(b64u_decode(s)?),
        _ => None,
    };
    if version <= 1 || salt.is_none() {
        let key_words = prepare_key_v1(password);
        let uh = stringhash_v1(&email.to_ascii_lowercase(), &key_words);
        Ok((a32_to_bytes(&key_words), uh))
    } else {
        let salt = salt.unwrap();
        let dk = pbkdf2_sha512(password.as_bytes(), &salt, 100_000, 32);
        let enc_key = dk[..16].to_vec();
        let uh = b64u_encode(&dk[16..32]);
        Ok((enc_key, uh))
    }
}

/// 单块（≤1MB）明文 MAC：CBC-MAC，初始状态 `nonce8||nonce8`，末块零填充。
pub fn chunk_mac(key_words: &[u32; 6], chunk: &[u8]) -> [u32; 4] {
    let mut key = [0u8; 16];
    for n in 0..4 {
        key[n * 4..n * 4 + 4].copy_from_slice(&key_words[n].to_be_bytes());
    }
    let aes = AesKey::new(&key).expect("AES-128 key");
    let mut nonce = [0u8; 8];
    for n in 0..2 {
        nonce[n * 4..n * 4 + 4].copy_from_slice(&key_words[4 + n].to_be_bytes());
    }
    let mut state = [0u8; 16];
    state[..8].copy_from_slice(&nonce);
    state[8..].copy_from_slice(&nonce);
    let mut data: Vec<u8> = chunk.to_vec();
    let pad = (16 - data.len() % 16) % 16;
    data.resize(data.len() + pad, 0);
    for c in data.chunks_exact(16) {
        let mut b = [0u8; 16];
        for i in 0..16 {
            b[i] = c[i] ^ state[i];
        }
        aes.encrypt_block(&mut b);
        state = b;
    }
    let w = a32_from_bytes(&state);
    [w[0], w[1], w[2], w[3]]
}

/// `condenseMacs`：把各 1MB 块的 MAC 压成最终 4 word。
pub fn condense_macs(key_words: &[u32; 6], macs: &[[u32; 4]]) -> [u32; 4] {
    let mut key = [0u8; 16];
    for n in 0..4 {
        key[n * 4..n * 4 + 4].copy_from_slice(&key_words[n].to_be_bytes());
    }
    let aes = AesKey::new(&key).expect("AES-128 key");
    let mut mac = [0u32; 4];
    for m in macs {
        for i in 0..4 {
            mac[i] ^= m[i];
        }
        let mut b = [0u8; 16];
        for i in 0..4 {
            b[i * 4..i * 4 + 4].copy_from_slice(&mac[i].to_be_bytes());
        }
        aes.encrypt_block(&mut b);
        for i in 0..4 {
            mac[i] = u32::from_be_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
        }
    }
    mac
}

/// 由上传用的 6 word 密钥 + 各 1MB 块 MAC 构造 8 word 节点文件密钥。
pub fn upload_file_key_words(key_words: &[u32; 6], macs: &[[u32; 4]]) -> [u32; 8] {
    let mac = condense_macs(key_words, macs);
    let w6 = mac[0] ^ mac[1];
    let w7 = mac[2] ^ mac[3];
    [
        key_words[0] ^ key_words[4],
        key_words[1] ^ key_words[5],
        key_words[2] ^ w6,
        key_words[3] ^ w7,
        key_words[4],
        key_words[5],
        w6,
        w7,
    ]
}

/// 从 8 word 文件密钥取出内容密钥与 nonce（供上传/下载加解密）。
pub fn file_key_content(key_words: &[u32; 8]) -> ([u8; 16], [u8; 8]) {
    let mut key = [0u8; 16];
    for i in 0..4 {
        let v = key_words[i] ^ key_words[i + 4];
        key[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    let mut nonce = [0u8; 8];
    nonce[..4].copy_from_slice(&key_words[4].to_be_bytes());
    nonce[4..].copy_from_slice(&key_words[5].to_be_bytes());
    (key, nonce)
}

/// 计算 Hashcash 解答的前缀（4 字节，小端自增）。
fn solve_hashcash_prefix(token: &[u8], easiness: u32, repeats: usize) -> [u8; 4] {
    let threshold: u32 = ((((easiness & 63) << 1) + 1) << (((easiness >> 6) * 7) + 3)) as u32;
    let slot = 48usize;
    let mut buf = vec![0u8; 4 + repeats * slot];
    for i in 0..repeats {
        let start = 4 + i * slot;
        let n = token.len().min(slot);
        buf[start..start + n].copy_from_slice(&token[..n]);
    }
    let mut prefix = [0u8; 4];
    loop {
        for j in 0..4 {
            prefix[j] = prefix[j].wrapping_add(1);
            if prefix[j] != 0 {
                break;
            }
        }
        buf[..4].copy_from_slice(&prefix);
        let digest = Sha256::digest(&buf);
        let v = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
        if v <= threshold {
            return prefix;
        }
    }
}

/// 计算 Mega 402 Hashcash 响应头值：`1:<token>:<base64url(prefix)>`。
///
/// `easiness` 来自 402 响应头 `X-Hashcash: 1:<easiness>:?:<token>`（客户端按 `cash[3]` 取 token）。
pub fn hashcash_solve(token_b64: &str, easiness: u32) -> Result<String, String> {
    let token = b64u_decode(token_b64)?;
    let prefix = solve_hashcash_prefix(&token, easiness, 262144);
    Ok(format!("1:{token_b64}:{}", b64u_encode(&prefix)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn fixture() -> std::collections::HashMap<String, String> {
        let txt = include_str!("../tests/fixtures/vectors.txt");
        let mut m = std::collections::HashMap::new();
        for line in txt.lines() {
            if let Some((k, v)) = line.split_once('=') {
                m.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
        m
    }

    #[test]
    fn base64url_roundtrip_and_tolerance() {
        let data = [0u8, 1, 2, 250, 251, 252, 253, 254, 255];
        let e = b64u_encode(&data);
        assert!(!e.contains('=') && !e.contains('+') && !e.contains('/'));
        assert_eq!(b64u_decode(&e).unwrap(), data);
        assert_eq!(b64u_decode(&format!("{e}=")).unwrap(), data);
        assert!(b64u_decode("%%%").is_err());
    }

    #[test]
    fn aes128_fips197_vector() {
        let key = hex("000102030405060708090a0b0c0d0e0f");
        let pt = hex("00112233445566778899aabbccddeeff");
        let ct = aes_ecb_encrypt(&key, &pt).unwrap();
        assert_eq!(ct, hex("69c4e0d86a7b0430d8cdb78070b4c55a"));
        assert_eq!(aes_ecb_decrypt(&key, &ct).unwrap(), pt);
    }

    #[test]
    fn aes256_fips197_vector() {
        let key = hex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f");
        let pt = hex("00112233445566778899aabbccddeeff");
        let ct = aes_ecb_encrypt(&key, &pt).unwrap();
        assert_eq!(ct, hex("8ea2b7ca516745bfeafc49904b496089"));
        assert_eq!(aes_ecb_decrypt(&key, &ct).unwrap(), pt);
    }

    #[test]
    fn aes_cbc_zeroiv_roundtrip() {
        let key = hex("000102030405060708090a0b0c0d0e0f");
        let data = vec![7u8; 48];
        let ct = aes_cbc_encrypt_zeroiv(&key, &data).unwrap();
        assert_ne!(ct[..16], data[..16]);
        assert_eq!(aes_cbc_decrypt_zeroiv(&key, &ct).unwrap(), data);
        assert!(aes_cbc_encrypt_zeroiv(&key, &[0u8; 5]).is_err());
    }

    #[test]
    fn ctr_nist_sp800_38a_vector() {
        // AES-128-CTR, key 2b7e151628aed2a6abf7158809cf4f3c, initial counter block
        // f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff -> keystream starts ec8cdf7398607cb0f2d75b615b3dc1e8
        let key = hex("2b7e151628aed2a6abf7158809cf4f3c");
        let nonce8 = hex("f0f1f2f3f4f5f6f7");
        let start = u64::from_be_bytes([0xf8, 0xf9, 0xfa, 0xfb, 0xfc, 0xfd, 0xfe, 0xff]);
        let pt = hex("6bc1bee22e409f96e93d7e117393172a");
        let ct = ctr_xor(&key, &nonce8, start, &pt).unwrap();
        assert_eq!(ct, hex("874d6191b620e3261bef6864990db6ce"));
        assert_eq!(ctr_xor(&key, &nonce8, start, &ct).unwrap(), pt);
    }

    #[test]
    fn ctr_streaming_equals_oneshot() {
        let key = hex("000102030405060708090a0b0c0d0e0f");
        let nonce = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 % 251) as u8).collect();
        let one = ctr_xor(&key, &nonce, 3, &data).unwrap();
        let mut st = CtrState::new(&key, &nonce, 3).unwrap();
        let mut multi = Vec::new();
        for chunk in data.chunks(13) {
            let mut c = chunk.to_vec();
            st.apply(&mut c);
            multi.extend_from_slice(&c);
        }
        assert_eq!(one, multi);
        // 从中途 counter 开始，等于整段解密后切到 16 字节对齐处
        let aligned = 16 * 5;
        let rest = ctr_xor(&key, &nonce, 3 + 5, &data[aligned..]).unwrap();
        assert_eq!(one[aligned..], rest[..]);
    }

    #[test]
    fn xor_half_key_shapes() {
        let raw16 = hex("000102030405060708090a0b0c0d0e0f");
        assert_eq!(xor_half_key(&raw16).unwrap(), raw16.as_slice());
        let raw32 = hex("000102030405060708090a0b0c0d0e0f0a0b0c0d0e0f10111213141516171819");
        let k = xor_half_key(&raw32).unwrap();
        assert_eq!(k.to_vec(), hex("0a0a0e0e0a0a16161a1a1e1e1a1a1616"));
        let (ck, nonce) = content_key_nonce(&raw32).unwrap();
        assert_eq!(ck, k);
        assert_eq!(nonce.to_vec(), hex("0a0b0c0d0e0f1011"));
        assert!(xor_half_key(&[0u8; 8]).is_err());
        assert!(content_key_nonce(&[0u8; 16]).is_err());
    }

    #[test]
    fn attr_roundtrip_and_fixture() {
        let f = fixture();
        let key = hex(&f["attr_key_hex"]);
        let name = &f["attr_name"];
        let attr = encrypt_attr(name, &key).unwrap();
        let (got, json) = decrypt_attr(&attr, &key).unwrap();
        assert_eq!(&got, name);
        assert_eq!(json["n"].as_str().unwrap(), name);
        // 与独立实现（Python cryptography）逐字节一致
        assert_eq!(attr, f["attr"]);
    }

    #[test]
    fn attr_preserves_extra_fields_on_rename() {
        let key = [9u8; 16];
        let mut v = serde_json::json!({"n": "old", "c": "hashvalue", "t": 1700000000i64});
        let a = encrypt_attr_json(&v, &key).unwrap();
        let (_n, mut json) = decrypt_attr(&a, &key).unwrap();
        json["n"] = serde_json::Value::String("new".into());
        v = json;
        let a2 = encrypt_attr_json(&v, &key).unwrap();
        let (n2, j2) = decrypt_attr(&a2, &key).unwrap();
        assert_eq!(n2, "new");
        assert_eq!(j2["c"].as_str().unwrap(), "hashvalue");
        assert_eq!(j2["t"].as_i64().unwrap(), 1700000000);
    }

    #[test]
    fn attr_garbage_fails_cleanly() {
        let key = [1u8; 16];
        assert!(decrypt_attr("", &key).is_err());
        assert!(decrypt_attr("QUJD", &key).is_err());
        let bad = b64u_encode(&[0u8; 32]);
        assert!(decrypt_attr(&bad, &key).is_err());
    }

    #[test]
    fn node_key_wrap_roundtrip_and_spec() {
        let master = hex("00112233445566778899aabbccddeeff");
        let raw = hex("0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20");
        let wrapped = wrap_node_key(&master, &raw).unwrap();
        assert_eq!(wrapped.len(), 43);
        let spec = format!("FakeHandle1:{wrapped}");
        let (owner, keypart) = parse_node_k_spec(&spec);
        assert_eq!(owner, Some("FakeHandle1"));
        assert_eq!(keypart, wrapped);
        assert_eq!(unwrap_node_key(&master, &spec).unwrap(), raw);
        // 带共享链的 "/" 形式：只取第一段
        let chain = format!("FakeHandle1:{wrapped}/anotherkey");
        assert_eq!(unwrap_node_key(&master, &chain).unwrap(), raw);
        // 目录 16 字节
        let raw16 = hex("0102030405060708090a0b0c0d0e0f10");
        let w16 = wrap_node_key(&master, &raw16).unwrap();
        assert_eq!(unwrap_node_key(&master, &w16).unwrap(), raw16);
        // RSA 长密钥交给上层
        let long = format!("{}:{}", "A".repeat(11), "B".repeat(50));
        assert_eq!(unwrap_node_key(&master, &long).unwrap_err(), "RSA");
    }

    #[test]
    fn pbkdf2_sha512_fixture() {
        let f = fixture();
        let dk = pbkdf2_sha512(
            f["pbkdf2_password"].as_bytes(),
            &hex(&f["pbkdf2_salt_hex"]),
            f["pbkdf2_iterations"].parse().unwrap(),
            32,
        );
        assert_eq!(hex(&f["pbkdf2_dk_hex"]), dk);
        // 2 迭代小向量（RFC 6070 风格，SHA-512）：交叉验证实现与多块长度
        let dk2 = pbkdf2_sha512(b"password", b"salt", 2, 32);
        assert_eq!(
            hex("e1d9c16aa681708a45f5c7c4e215ceb66e011a2e9f0040713f18aefdb866d53c"),
            dk2
        );
        let dk64 = pbkdf2_sha512(b"password", b"salt", 1, 64);
        assert_eq!(
            hex("867f70cf1ade02cff3752599a3a53dc4af34c7a669815ae5d513554e1c8cf252c02d470a285a0501bad999bfe943c08f050235d7d68b1da55e63f73b60a57fce"),
            dk64
        );
    }

    #[test]
    fn v1_prepare_key_and_stringhash_fixture() {
        let f = fixture();
        let kw = prepare_key_v1(&f["v1_password"]);
        let expect: Vec<u32> = f["v1_key_words"]
            .split(',')
            .map(|x| x.parse().unwrap())
            .collect();
        assert_eq!(kw.to_vec(), expect);
        let uh = stringhash_v1(&f["v1_email"], &kw);
        assert_eq!(uh, f["v1_uh"]);
        assert_eq!(uh.len(), 11);
    }

    #[test]
    fn derive_login_v1_and_v2() {
        let f = fixture();
        // v1：无 salt / v=1 都走 v1
        let (k1, uh1) = derive_login("User@Example.com", &f["v1_password"], 1, None).unwrap();
        assert_eq!(uh1, f["v1_uh"]);
        assert_eq!(k1.len(), 16);
        let (_, uh1b) = derive_login("user@example.com", &f["v1_password"], 0, Some("")).unwrap();
        assert_eq!(uh1b, f["v1_uh"]);
        // v2：PBKDF2 → enc_key=前 16 字节，uh=后 16 字节 base64url
        let (k2, uh2) = derive_login(
            "x@y.z",
            &f["pbkdf2_password"],
            2,
            Some(&b64u_encode(&hex(&f["pbkdf2_salt_hex"]))),
        )
        .unwrap();
        let dk = hex(&f["pbkdf2_dk_hex"]);
        assert_eq!(k2, dk[..16]);
        assert_eq!(uh2, b64u_encode(&dk[16..32]));
        assert_eq!(uh2.len(), 22);
    }

    #[test]
    fn upload_mac_and_filekey_fixture() {
        let f = fixture();
        let words6: Vec<u32> = f["upload_words6"]
            .split(',')
            .map(|x| x.parse().unwrap())
            .collect();
        let mut w = [0u32; 6];
        w.copy_from_slice(&words6);
        let plain = f["upload_plain_utf8"].replace("\\n", "\n");
        let mac = chunk_mac(&w, plain.as_bytes());
        let fw = upload_file_key_words(&w, &[mac]);
        let mut fk = Vec::new();
        for x in fw {
            fk.extend_from_slice(&x.to_be_bytes());
        }
        assert_eq!(hex(&f["upload_filekey_hex"]), fk);
        assert_eq!(fw[6], f["upload_w6"].parse::<u32>().unwrap());
        assert_eq!(fw[7], f["upload_w7"].parse::<u32>().unwrap());
        // 内容密钥 = XOR 半密钥；nonce = w[4]||w[5]
        let (ck, nonce) = file_key_content(&fw);
        let ct = hex(&f["upload_ct_hex"]);
        let pt = ctr_xor(&ck, &nonce, 0, &ct).unwrap();
        assert_eq!(pt, plain.as_bytes());
    }

    #[test]
    fn upload_multichunk_mac_uses_1mib_boundaries() {
        let w = [1u32, 2, 3, 4, 5, 6];
        let data: Vec<u8> = (0..0x100000 + 77).map(|i| (i % 251) as u8).collect();
        let m1 = chunk_mac(&w, &data[..0x100000]);
        let m2 = chunk_mac(&w, &data[0x100000..]);
        let a = upload_file_key_words(&w, &[m1, m2]);
        let combined = chunk_mac(&w, &data);
        let b = upload_file_key_words(&w, &[combined]);
        // 1MB 边界处重开 CBC-MAC 状态，与「整文件一块」结果不同（证明分块实现生效）
        assert_ne!(a, b);
        // 两块 condense 等价于手工公式
        let mac = condense_macs(&w, &[m1, m2]);
        assert_eq!(a[6], mac[0] ^ mac[1]);
        assert_eq!(a[7], mac[2] ^ mac[3]);
    }

    #[test]
    fn hashcash_solution_matches_verifier() {
        // 用重复次数较少的内部版本以便单测快速完成；阈值逻辑与生产一致。
        let token = [7u8; 48];
        let prefix = solve_hashcash_prefix(&token, 255, 8);
        // 独立验证：构造 buffer 并按规则检查哈希前 4 字节 <= 阈值
        let mut buf = vec![0u8; 4 + 8 * 48];
        for i in 0..8 {
            buf[4 + i * 48..4 + i * 48 + 48].copy_from_slice(&token);
        }
        buf[..4].copy_from_slice(&prefix);
        let digest = Sha256::digest(&buf);
        let v = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
        let threshold = 127u32 << 24;
        assert!(v <= threshold);
        // 公网 token 的 base64url 往返
        let tok_b64 = b64u_encode(&token);
        assert_eq!(b64u_decode(&tok_b64).unwrap(), token);
    }
}
