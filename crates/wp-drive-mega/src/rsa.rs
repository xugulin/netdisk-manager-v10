//! Mega 登录用 RSA 私钥解析与原生解密（无填充，Mega 自定义 MPI 封装）。
//!
//! 逆向自网页端 `crypto_decodeprivkey` / `crypto_rsadecrypt`（Mega v7.12.0 bundle）：
//!
//! * `privk` 明文（AES-ECB 用主密钥解密后）是 4 段 MPI：`q, p, d, u`；每段前缀 2 字节
//!   大端「位长度」，随后 `ceil(bits/8)` 字节大端整数；尾部补零（< 16 字节）。
//! * `csid` 是 MPI 封装的 2048 位 RSA 密文；`privk` 解出 `n = p*q`、`d` 后用原生 RSA
//!   （`c^d mod n`）得到 modulus 字节长度的明文。
//! * 明文后处理（与 JS 完全一致）：若 `plain[1] != 0` 则左侧补一个 0 字节；去掉前 2 字节，
//!   得到 255 字节；前 43 字节 base64url 即 `sid`；偏移 16..27 的 11 字节即用户 handle。
//!
//! 大整数用 32 位 limb + Montgomery 乘，2048 位模幂在 debug 下也在毫秒级。

/// 大端无符号整数（小端 limb 存储）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BigUint {
    limbs: Vec<u32>,
}

impl BigUint {
    pub fn from_be_bytes(bytes: &[u8]) -> Self {
        let mut limbs = Vec::with_capacity((bytes.len() + 3) / 4);
        let mut i = bytes.len();
        while i > 0 {
            let start = i.saturating_sub(4);
            let mut v = 0u32;
            for &b in &bytes[start..i] {
                v = (v << 8) | b as u32;
            }
            limbs.push(v);
            i = start;
        }
        while limbs.last() == Some(&0) {
            limbs.pop();
        }
        Self { limbs }
    }

    pub fn from_u32(v: u32) -> Self {
        if v == 0 {
            Self { limbs: vec![] }
        } else {
            Self { limbs: vec![v] }
        }
    }

    pub fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    pub fn bit_len(&self) -> usize {
        match self.limbs.last() {
            None => 0,
            Some(&top) => (self.limbs.len() - 1) * 32 + (32 - top.leading_zeros() as usize),
        }
    }

    /// 定长大端输出（左侧补 0；若数值超过 `len` 字节则报错）。
    pub fn to_be_bytes_padded(&self, len: usize) -> Result<Vec<u8>, String> {
        let mut out = vec![0u8; len];
        let need = (self.bit_len() + 7) / 8;
        if need > len {
            return Err(format!("整数需要 {need} 字节，超过目标 {len} 字节"));
        }
        let mut pos = len;
        for &w in &self.limbs {
            let be = w.to_be_bytes();
            for &b in be.iter().rev() {
                if pos == 0 {
                    break;
                }
                pos -= 1;
                out[pos] = b;
            }
        }
        Ok(out)
    }

    fn cmp_val(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        if self.limbs.len() != other.limbs.len() {
            return self.limbs.len().cmp(&other.limbs.len());
        }
        for i in (0..self.limbs.len()).rev() {
            match self.limbs[i].cmp(&other.limbs[i]) {
                Ordering::Equal => {}
                o => return o,
            }
        }
        Ordering::Equal
    }

    fn sub_assign(&mut self, other: &Self) {
        let mut borrow: i64 = 0;
        for i in 0..self.limbs.len() {
            let b = if i < other.limbs.len() {
                other.limbs[i] as i64
            } else {
                0
            };
            let mut d = self.limbs[i] as i64 - b - borrow;
            if d < 0 {
                d += 1i64 << 32;
                borrow = 1;
            } else {
                borrow = 0;
            }
            self.limbs[i] = d as u32;
        }
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    /// 乘法（schoolbook，足够 1024×1024 位算 n = p*q）。
    pub fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::from_u32(0);
        }
        let mut out = vec![0u32; self.limbs.len() + other.limbs.len()];
        for i in 0..self.limbs.len() {
            let mut carry: u64 = 0;
            for j in 0..other.limbs.len() {
                let cur = out[i + j] as u64
                    + self.limbs[i] as u64 * other.limbs[j] as u64
                    + carry;
                out[i + j] = cur as u32;
                carry = cur >> 32;
            }
            let mut k = i + other.limbs.len();
            while carry != 0 {
                let cur = out[k] as u64 + carry;
                out[k] = cur as u32;
                carry = cur >> 32;
                k += 1;
            }
        }
        while out.last() == Some(&0) {
            out.pop();
        }
        Self { limbs: out }
    }
}

fn limbs_of_lim(v: &BigUint, len: usize) -> Vec<u32> {
    let mut out = vec![0u32; len];
    let n = v.limbs.len().min(len);
    out[..n].copy_from_slice(&v.limbs[..n]);
    out
}

fn mod_norm_limbs(v: &BigUint, n: &[u32]) -> Vec<u32> {
    let mut x = limbs_of_lim(v, n.len());
    while ge_limbs(&x, n) {
        sub_limbs(&mut x, n);
    }
    x
}

fn ge_limbs(a: &[u32], b: &[u32]) -> bool {
    for i in (0..a.len()).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

fn sub_limbs(a: &mut [u32], b: &[u32]) {
    let mut borrow: i64 = 0;
    for i in 0..a.len() {
        let mut d = a[i] as i64 - b[i] as i64 - borrow;
        if d < 0 {
            d += 1i64 << 32;
            borrow = 1;
        } else {
            borrow = 0;
        }
        a[i] = d as u32;
    }
}

/// Montgomery 乘法：`a*b*R^-1 mod n`（`a,b < n`，`n` 为奇数）。
fn mont_mul(a: &[u32], b: &[u32], n: &[u32], n0inv: u32) -> Vec<u32> {
    let l = n.len();
    let mut t = vec![0u32; l + 2];
    for i in 0..l {
        let ai = a[i] as u64;
        let mut carry: u64 = 0;
        for j in 0..l {
            let s = t[j] as u64 + ai * b[j] as u64 + carry;
            t[j] = s as u32;
            carry = s >> 32;
        }
        let s = t[l] as u64 + carry;
        t[l] = s as u32;
        t[l + 1] = (s >> 32) as u32;

        let m = t[0].wrapping_mul(n0inv);
        let mut carry: u64 = 0;
        for j in 0..l {
            let s = t[j] as u64 + m as u64 * n[j] as u64 + carry;
            t[j] = s as u32;
            carry = s >> 32;
        }
        let s = t[l] as u64 + carry;
        t[l] = s as u32;
        t[l + 1] = t[l + 1].wrapping_add((s >> 32) as u32);

        for j in 0..l {
            t[j] = t[j + 1];
        }
        t[l] = t[l + 1];
        t[l + 1] = 0;
    }
    let hi = t[l];
    let mut res = t[..l].to_vec();
    if hi != 0 || ge_limbs(&res, n) {
        sub_limbs(&mut res, n);
    }
    res
}

fn n0inv_of(n0: u32) -> u32 {
    let mut inv: u32 = 1;
    for _ in 0..5 {
        inv = inv.wrapping_mul(2u32.wrapping_sub(n0.wrapping_mul(inv)));
    }
    inv.wrapping_neg()
}

/// `R^2 mod n`（R = 2^(32L)），用反复倍增避免除法。
fn r2_mod(n: &[u32]) -> Vec<u32> {
    let l = n.len();
    let mut x = vec![0u32; l];
    x[0] = 1;
    for _ in 0..(64 * l) {
        let mut carry = 0u32;
        for w in x.iter_mut() {
            let nc = *w >> 31;
            *w = (*w << 1) | carry;
            carry = nc;
        }
        if carry != 0 || ge_limbs(&x, n) {
            sub_limbs(&mut x, n);
        }
    }
    x
}

fn mont_pow(base: &BigUint, exp: &BigUint, n: &[u32]) -> Vec<u32> {
    let l = n.len();
    let n0inv = n0inv_of(n[0]);
    let r2 = r2_mod(n);
    let base_l = mod_norm_limbs(base, n);
    let base_m = mont_mul(&base_l, &r2, n, n0inv);
    let mut one = vec![0u32; l];
    one[0] = 1;
    let mut acc = mont_mul(&one, &r2, n, n0inv);
    let bits = exp.bit_len();
    for i in (0..bits).rev() {
        acc = mont_mul(&acc, &acc, n, n0inv);
        let limb = i / 32;
        let bit = (exp.limbs[limb] >> (i % 32)) & 1;
        if bit == 1 {
            acc = mont_mul(&acc, &base_m, n, n0inv);
        }
    }
    mont_mul(&acc, &one, n, n0inv)
}

/// 解析后的 Mega RSA 私钥（只需要 n 与 d）。
#[derive(Debug, Clone)]
pub struct MegaRsaKey {
    pub n: BigUint,
    pub d: BigUint,
    pub p: BigUint,
    pub q: BigUint,
    /// `n` 的字节长度（RSA 明文定长）。
    pub modulus_bytes: usize,
}

/// 解析 Mega `privk` 明文（4 段 MPI：q, p, d, u）。
pub fn decode_privk(privk: &[u8]) -> Result<MegaRsaKey, String> {
    let mut pos = 0usize;
    let mut comps: Vec<BigUint> = Vec::with_capacity(4);
    for _ in 0..4 {
        if privk.len() < pos + 2 {
            return Err("privk 数据不足以读取分量长度".into());
        }
        let bits = ((privk[pos] as usize) << 8) | privk[pos + 1] as usize;
        pos += 2;
        let l = (bits + 7) >> 3;
        if privk.len() < pos + l {
            return Err("privk 分量越界".into());
        }
        comps.push(BigUint::from_be_bytes(&privk[pos..pos + l]));
        pos += l;
    }
    if privk.len() - pos >= 16 {
        return Err("privk 尾部填充异常".into());
    }
    let q = comps[0].clone();
    let p = comps[1].clone();
    let d = comps[2].clone();
    let _u = comps[3].clone();
    if p.bit_len() <= 1000 || q.bit_len() <= 1000 || d.bit_len() <= 2000 {
        return Err(format!(
            "privk 位长不合法（p={} q={} d={}）",
            p.bit_len(),
            q.bit_len(),
            d.bit_len()
        ));
    }
    let n = p.mul(&q);
    let modulus_bytes = (n.bit_len() + 7) / 8;
    if modulus_bytes != 256 {
        return Err(format!("RSA 模长异常：{modulus_bytes} 字节（期望 2048 位）"));
    }
    Ok(MegaRsaKey {
        n,
        d,
        p,
        q,
        modulus_bytes,
    })
}

/// 原生 RSA 解密：返回 modulus 字节长度的大端明文。
pub fn rsa_raw_decrypt(key: &MegaRsaKey, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    let c = BigUint::from_be_bytes(ciphertext);
    if c.cmp_val(&key.n) != std::cmp::Ordering::Less {
        return Err("RSA 密文不小于模数".into());
    }
    let mut n_limbs = key.n.limbs.clone();
    n_limbs.resize(key.modulus_bytes / 4, 0);
    let out = mont_pow(&c, &key.d, &n_limbs);
    let mut big = BigUint { limbs: out };
    while big.limbs.last() == Some(&0) {
        big.limbs.pop();
    }
    big.to_be_bytes_padded(key.modulus_bytes)
}

/// 按 Mega 网页端 `crypto_rsadecrypt` 的后处理：产出 `(sid, user_handle)`。
///
/// `csid` 为 base64url(MPI)（2 字节位长 + 密文），`privk_raw` 为 AES-ECB 解密后的私钥明文。
pub fn decrypt_csid(csid_b64: &str, privk_raw: &[u8]) -> Result<(String, String), String> {
    let key = decode_privk(privk_raw)?;
    let csid = crate::crypto::b64u_decode(csid_b64)?;
    if csid.len() < 2 {
        return Err("csid 过短".into());
    }
    let bits = ((csid[0] as usize) << 8) | csid[1] as usize;
    let l = (bits + 7) >> 3;
    if csid.len() < 2 + l {
        return Err("csid MPI 越界".into());
    }
    let ct = &csid[2..2 + l];
    let raw = rsa_raw_decrypt(&key, ct)?;
    // JS: if (cleartext.length < privkey[0].length) 左侧补 0（此处已定长，不触发）
    //     if (cleartext.charCodeAt(1) !== 0) cleartext = '\0' + cleartext;
    //     return cleartext.substr(2);
    let mut padded = raw;
    if padded.get(1).copied().unwrap_or(0) != 0 {
        padded.insert(0, 0);
    }
    if padded.len() < 3 {
        return Err("RSA 明文过短".into());
    }
    let now = &padded[2..];
    if now.len() != 255 {
        return Err(format!("会话明文长度异常：{}（期望 255）", now.len()));
    }
    let sid = crate::crypto::b64u_encode(&now[..43]);
    let handle = std::str::from_utf8(&now[16..27])
        .map_err(|_| "会话明文中的 handle 非 UTF-8".to_string())?
        .to_string();
    Ok((sid, handle))
}

/// 解密 RSA 包装的节点密钥（共享/历史节点）：`k` 的长 key 段是 MPI 封装的 RSA 密文。
///
/// 返回原始节点密钥（目录 16 字节 / 文件 32 字节）。
pub fn decrypt_node_key(k_b64: &str, privk_raw: &[u8], is_dir: bool) -> Result<Vec<u8>, String> {
    let key = decode_privk(privk_raw)?;
    decrypt_node_key_with(&key, k_b64, is_dir)
}

/// 同 [`decrypt_node_key`]，使用已解析的私钥（批量解密节点时避免重复解析）。
pub fn decrypt_node_key_with(key: &MegaRsaKey, k_b64: &str, is_dir: bool) -> Result<Vec<u8>, String> {
    let raw = crate::crypto::b64u_decode(k_b64)?;
    if raw.len() < 2 {
        return Err("RSA 节点密钥过短".into());
    }
    let bits = ((raw[0] as usize) << 8) | raw[1] as usize;
    let l = (bits + 7) >> 3;
    if raw.len() < 2 + l {
        return Err("RSA 节点密钥 MPI 越界".into());
    }
    let plain = rsa_raw_decrypt(key, &raw[2..2 + l])?;
    let mut padded = plain;
    if padded.get(1).copied().unwrap_or(0) != 0 {
        padded.insert(0, 0);
    }
    if padded.len() < 3 {
        return Err("RSA 节点密钥明文过短".into());
    }
    let body = &padded[2..];
    let need = if is_dir { 16 } else { 32 };
    if body.len() < need {
        return Err(format!("RSA 节点密钥明文长度不足（{} < {need}）", body.len()));
    }
    Ok(body[..need].to_vec())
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

    #[test]
    fn biguint_basics() {
        let a = BigUint::from_be_bytes(&[0x01, 0x02, 0x03]);
        assert_eq!(a.bit_len(), 17);
        assert_eq!(a.to_be_bytes_padded(3).unwrap(), vec![1, 2, 3]);
        assert_eq!(a.to_be_bytes_padded(2).is_err(), true);
        let b = BigUint::from_be_bytes(&hex("00ffffffff"));
        assert_eq!(b.bit_len(), 32);
        let c = a.mul(&BigUint::from_u32(0x100));
        assert_eq!(c.to_be_bytes_padded(4).unwrap(), vec![1, 2, 3, 0]);
        assert!(BigUint::from_u32(0).is_zero());
        let mut x = BigUint::from_be_bytes(&[0x10, 0x00]);
        x.sub_assign(&BigUint::from_u32(1));
        assert_eq!(x.to_be_bytes_padded(2).unwrap(), vec![0x0f, 0xff]);
    }

    #[test]
    fn decode_privk_rejects_garbage() {
        assert!(decode_privk(&[]).is_err());
        assert!(decode_privk(&[0, 0, 0, 0]).is_err());
        // 4 段全 0 位长 → 位长校验失败
        let mut z = Vec::new();
        for _ in 0..4 {
            z.extend_from_slice(&[0, 0]);
        }
        assert!(decode_privk(&z).is_err());
    }

    #[test]
    fn mont_pow_matches_small() {
        // 3^5 mod 7 = 5
        assert_eq!(mont_pow(&BigUint::from_u32(3), &BigUint::from_u32(5), &[7u32]), vec![5]);
        // 2^10 mod 1009 = 15
        assert_eq!(mont_pow(&BigUint::from_u32(2), &BigUint::from_u32(10), &[1009u32]), vec![15]);
        // 5^0 mod 7 = 1
        assert_eq!(mont_pow(&BigUint::from_u32(5), &BigUint::from_u32(0), &[7u32]), vec![1]);
    }

    fn fixture() -> (Vec<u8>, String, String, String) {
        let txt = include_str!("../tests/fixtures/rsa_vector.txt");
        let mut privk_hex = String::new();
        let mut csid = String::new();
        let mut sid = String::new();
        let mut handle = String::new();
        for line in txt.lines() {
            if let Some(v) = line.strip_prefix("privk_hex=") {
                privk_hex = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("csid=") {
                csid = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("sid=") {
                sid = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("handle=") {
                handle = v.trim().to_string();
            }
        }
        (hex(&privk_hex), csid, sid, handle)
    }

    #[test]
    fn rsa_fixture_privk_shape() {
        let (raw, _, _, _) = fixture();
        let key = decode_privk(&raw).expect("privk 应能解析");
        assert_eq!(key.modulus_bytes, 256);
        assert_eq!(key.p.bit_len(), 1024);
        assert_eq!(key.q.bit_len(), 1024);
        assert!(key.d.bit_len() > 2000);
        assert_eq!(key.n.bit_len(), 2048);
    }

    #[test]
    fn rsa_fixture_decrypts_to_sid_and_handle() {
        let (raw, csid, sid, handle) = fixture();
        let (got_sid, got_handle) = decrypt_csid(&csid, &raw).expect("csid 应能解密");
        assert_eq!(got_sid, sid);
        assert_eq!(got_handle, handle);
        assert_eq!(got_sid.len(), 58);
        assert_eq!(got_handle.len(), 11);
    }

    #[test]
    fn csid_bad_input_errors() {
        let (raw, _, _, _) = fixture();
        assert!(decrypt_csid("QUJD", &raw).is_err());
        assert!(decrypt_csid("", &raw).is_err());
        assert!(decrypt_csid("AAAA", &[]).is_err());
    }
}
