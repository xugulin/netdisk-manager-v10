//! 最小 RSA 公钥加密实现（上传 `EncryptionText` 用）。
//!
//! 天翼云盘上传接口（`upload.cloud.189.cn`）每次请求都要带：
//!
//! * `PkId`：`/api/security/generateRsaKey.action` 返回的密钥 id；
//! * `EncryptionText`：把本次随机串 `d`（AES 密钥来源）用该公钥做 **RSA PKCS#1 v1.5** 加密后
//!   的 base64；公钥是 base64 的 DER `SubjectPublicKeyInfo`（1024 位）。
//!
//! 项目依赖里没有 RSA crate，这里只实现「解析 DER 公钥 + PKCS#1 v1.5 填充 + 大整数模幂」，
//! 不引入新依赖；纯函数、可单测（与 Python `pow(m, e, n)` 对过向量）。

use base64::Engine;

/// 小端 32 位 limb 大整数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BigUint {
    limbs: Vec<u32>,
}

impl BigUint {
    pub(crate) fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    pub(crate) fn from_u64(v: u64) -> Self {
        let mut limbs = Vec::new();
        let lo = v as u32;
        let hi = (v >> 32) as u32;
        if hi != 0 {
            limbs.push(lo);
            limbs.push(hi);
        } else if lo != 0 {
            limbs.push(lo);
        }
        Self { limbs }
    }

    pub(crate) fn from_be_bytes(bytes: &[u8]) -> Self {
        let mut i = bytes.len();
        let mut limbs = Vec::new();
        while i > 0 {
            let start = i.saturating_sub(4);
            let mut v = 0u32;
            for &b in &bytes[start..i] {
                v = (v << 8) | b as u32;
            }
            limbs.push(v);
            i = start;
        }
        Self::trim(limbs)
    }

    pub(crate) fn to_be_bytes(&self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let raw = self.to_be_bytes_trimmed();
        if raw.len() >= len {
            out.copy_from_slice(&raw[raw.len() - len..]);
        } else {
            out[len - raw.len()..].copy_from_slice(&raw);
        }
        out
    }

    pub(crate) fn to_be_bytes_trimmed(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.limbs.len() * 4);
        for (idx, limb) in self.limbs.iter().enumerate().rev() {
            let bytes = limb.to_be_bytes();
            if idx == self.limbs.len() - 1 {
                let first = bytes.iter().position(|b| *b != 0).unwrap_or(3);
                out.extend_from_slice(&bytes[first..]);
            } else {
                out.extend_from_slice(&bytes);
            }
        }
        if out.is_empty() {
            out.push(0);
        }
        out
    }

    fn trim(mut limbs: Vec<u32>) -> Self {
        while limbs.last() == Some(&0) {
            limbs.pop();
        }
        Self { limbs }
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn bit_len(&self) -> usize {
        match self.limbs.last() {
            None => 0,
            Some(top) => (self.limbs.len() - 1) * 32 + (32 - top.leading_zeros() as usize),
        }
    }

    fn bit(&self, i: usize) -> bool {
        let limb = i / 32;
        if limb >= self.limbs.len() {
            return false;
        }
        (self.limbs[limb] >> (i % 32)) & 1 == 1
    }

    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        if self.limbs.len() != other.limbs.len() {
            return self.limbs.len().cmp(&other.limbs.len());
        }
        for i in (0..self.limbs.len()).rev() {
            match self.limbs[i].cmp(&other.limbs[i]) {
                Ordering::Equal => continue,
                o => return o,
            }
        }
        Ordering::Equal
    }

    #[allow(dead_code)]
    fn add(&self, other: &Self) -> Self {
        let n = self.limbs.len().max(other.limbs.len());
        let mut out = Vec::with_capacity(n + 1);
        let mut carry = 0u64;
        for i in 0..n {
            let a = *self.limbs.get(i).unwrap_or(&0) as u64;
            let b = *other.limbs.get(i).unwrap_or(&0) as u64;
            let s = a + b + carry;
            out.push(s as u32);
            carry = s >> 32;
        }
        if carry != 0 {
            out.push(carry as u32);
        }
        Self::trim(out)
    }

    /// self -= other（要求 self >= other）。
    fn sub_assign(&mut self, other: &Self) {
        let mut borrow = 0i64;
        for i in 0..self.limbs.len() {
            let a = self.limbs[i] as i64;
            let b = *other.limbs.get(i).unwrap_or(&0) as i64;
            let mut d = a - b - borrow;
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

    fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        let mut out = vec![0u32; self.limbs.len() + other.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let a = a as u64;
            if a == 0 {
                continue;
            }
            let mut carry = 0u64;
            for (j, &b) in other.limbs.iter().enumerate() {
                let t = out[i + j] as u64 + a * b as u64 + carry;
                out[i + j] = t as u32;
                carry = t >> 32;
            }
            let mut k = i + other.limbs.len();
            while carry != 0 {
                let t = out[k] as u64 + carry;
                out[k] = t as u32;
                carry = t >> 32;
                k += 1;
                if k >= out.len() {
                    out.push(0);
                }
            }
        }
        Self::trim(out)
    }

    /// self <<= 1。
    fn shl1(&mut self) {
        let mut carry = 0u32;
        for limb in self.limbs.iter_mut() {
            let next = *limb >> 31;
            *limb = (*limb << 1) | carry;
            carry = next;
        }
        if carry != 0 {
            self.limbs.push(carry);
        }
    }

    fn set_bit0(&mut self) {
        if self.limbs.is_empty() {
            self.limbs.push(1);
        } else {
            self.limbs[0] |= 1;
        }
    }

    /// self mod m（按位长除法；要求 m != 0）。
    fn rem(&self, m: &Self) -> Self {
        let mut rem = Self::zero();
        for i in (0..self.bit_len()).rev() {
            rem.shl1();
            if self.bit(i) {
                rem.set_bit0();
            }
            if rem.cmp(m) != std::cmp::Ordering::Less {
                rem.sub_assign(m);
            }
        }
        rem
    }

    /// (self ^ exp) mod m；exp 为小端字节（本协议 e=65537）。
    pub(crate) fn mod_pow(&self, exp: &[u8], m: &Self) -> Self {
        let base = self.rem(m);
        let mut result = Self::from_u64(1);
        let mut started = false;
        // exp 是大端字节序（MSB 在前），从左到右逐位做平方-乘。
        for byte in exp.iter() {
            for bit in (0..8).rev() {
                if started {
                    result = result.mul(&result).rem(m);
                }
                if (byte >> bit) & 1 == 1 {
                    if started {
                        result = result.mul(&base).rem(m);
                    } else {
                        result = base.clone();
                        started = true;
                    }
                }
            }
        }
        if !started {
            return Self::from_u64(1).rem(m);
        }
        result
    }
}

/// 解析出的 RSA 公钥。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RsaPublicKey {
    pub n: BigUint,
    pub e: Vec<u8>,
    /// 模长（字节）。
    pub size: usize,
}

fn read_tlv<'a>(data: &'a [u8], pos: &mut usize) -> Option<(u8, &'a [u8])> {
    let tag = *data.get(*pos)?;
    *pos += 1;
    let first = *data.get(*pos)?;
    *pos += 1;
    let len = if first & 0x80 == 0 {
        first as usize
    } else {
        let n = (first & 0x7f) as usize;
        if n == 0 || n > 4 {
            return None;
        }
        let mut v = 0usize;
        for _ in 0..n {
            v = (v << 8) | *data.get(*pos)? as usize;
            *pos += 1;
        }
        v
    };
    let end = pos.checked_add(len)?;
    if end > data.len() {
        return None;
    }
    let value = &data[*pos..end];
    *pos = end;
    Some((tag, value))
}

/// 解析 DER `SubjectPublicKeyInfo`（`SEQUENCE { AlgorithmIdentifier, BIT STRING }`）。
pub(crate) fn parse_rsa_public_key_der(der: &[u8]) -> Option<RsaPublicKey> {
    let mut pos = 0usize;
    let (tag, seq) = read_tlv(der, &mut pos)?;
    if tag != 0x30 {
        return None;
    }
    let mut p = 0usize;
    let (alg_tag, _alg) = read_tlv(seq, &mut p)?;
    if alg_tag != 0x30 {
        return None;
    }
    let (bs_tag, bitstr) = read_tlv(seq, &mut p)?;
    if bs_tag != 0x03 || bitstr.is_empty() || bitstr[0] != 0 {
        return None;
    }
    let inner = &bitstr[1..];
    let mut q = 0usize;
    let (rsa_tag, rsa) = read_tlv(inner, &mut q)?;
    if rsa_tag != 0x30 {
        return None;
    }
    let mut r = 0usize;
    let (n_tag, n_bytes) = read_tlv(rsa, &mut r)?;
    if n_tag != 0x02 {
        return None;
    }
    let (e_tag, e_bytes) = read_tlv(rsa, &mut r)?;
    if e_tag != 0x02 {
        return None;
    }
    let n_bytes = n_bytes.strip_prefix(&[0u8]).unwrap_or(n_bytes);
    let e_bytes = e_bytes.strip_prefix(&[0u8]).unwrap_or(e_bytes);
    if n_bytes.is_empty() || e_bytes.is_empty() || e_bytes.len() > 8 {
        return None;
    }
    let n = BigUint::from_be_bytes(n_bytes);
    // 最小模长 512 位、最大 4096 位（本接口固定 1024 位）。
    let bits = n.bit_len();
    if !(512..=4096).contains(&bits) {
        return None;
    }
    Some(RsaPublicKey {
        size: (bits + 7) / 8,
        n,
        e: e_bytes.to_vec(),
    })
}

/// PKCS#1 v1.5 加密填充：`00 02 PS 00 M`（PS 为非零随机字节）。
/// `ps` 可注入（单测用固定值）；生产传入 None 走随机。
pub(crate) fn pkcs1_pad(msg: &[u8], size: usize, ps: Option<&[u8]>) -> Option<Vec<u8>> {
    if size < 11 || msg.len() > size - 11 {
        return None;
    }
    let ps_len = size - 3 - msg.len();
    let ps_bytes: Vec<u8> = match ps {
        Some(fixed) => {
            if fixed.len() != ps_len {
                return None;
            }
            fixed.to_vec()
        }
        None => {
            use rand::Rng;
            let mut rng = rand::thread_rng();
            let mut v = Vec::with_capacity(ps_len);
            while v.len() < ps_len {
                let b: u8 = rng.gen_range(1..=255);
                v.push(b);
            }
            v
        }
    };
    let mut out = Vec::with_capacity(size);
    out.push(0x00);
    out.push(0x02);
    out.extend_from_slice(&ps_bytes);
    out.push(0x00);
    out.extend_from_slice(msg);
    Some(out)
}

/// 用 DER 公钥直接加密一段明文（PKCS#1 v1.5），返回密文字节。
pub(crate) fn rsa_encrypt_der(der: &[u8], msg: &[u8]) -> Option<Vec<u8>> {
    let key = parse_rsa_public_key_der(der)?;
    let padded = pkcs1_pad(msg, key.size, None)?;
    let m = BigUint::from_be_bytes(&padded);
    let c = m.mod_pow(&key.e, &key.n);
    Some(c.to_be_bytes(key.size))
}

/// 用 base64 的 DER 公钥加密，返回 base64 密文（`EncryptionText` 头值）。
pub(crate) fn rsa_encrypt_b64(pubkey_b64: &str, msg: &[u8]) -> Option<String> {
    let der = base64::engine::general_purpose::STANDARD
        .decode(pubkey_b64.trim())
        .ok()?;
    let c = rsa_encrypt_der(&der, msg)?;
    Some(base64::engine::general_purpose::STANDARD.encode(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用 1024 位公钥（临时生成、仅用于单测，不对应任何真实账号密钥）。
    const TEST_SPKI: &str = "MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQC6RPaIzyNbqQym5XnP1+cL/hpNu8yqJ0Kta26o1vziAcnFbreGUSbSPMSoGPcxS2nqbu8jO4I3ApCU5gq8iw4V91SzTfMaJ8vpnDSXe0ffXw1PdUUp6t3s/n9ODUMm2r0Ytt9UHQ2jlTRGz+isOTO1GcL1OoknLxFFHI8HTa4HmwIDAQAB";

    #[test]
    fn mod_pow_small_vector() {
        // 65^17 mod 3233 = 2790（RSA 教科书向量）
        let m = BigUint::from_u64(65);
        let e = 17u64.to_be_bytes();
        let n = BigUint::from_u64(3233);
        assert_eq!(m.mod_pow(&e, &n), BigUint::from_u64(2790));
    }

    #[test]
    fn bigint_ops() {
        let a = BigUint::from_be_bytes(&[0x01, 0x00, 0x00, 0x00, 0x00]); // 2^32
        let b = BigUint::from_u64(0xffff_ffff);
        let s = a.add(&b);
        assert_eq!(s, BigUint::from_be_bytes(&[0x01, 0xff, 0xff, 0xff, 0xff]));
        let p = a.mul(&b);
        assert_eq!(p, BigUint::from_be_bytes(&[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]));
        assert_eq!(BigUint::from_u64(1000).rem(&BigUint::from_u64(7)), BigUint::from_u64(6));
    }

    #[test]
    fn parse_test_spki() {
        let der = base64::engine::general_purpose::STANDARD
            .decode(TEST_SPKI)
            .unwrap();
        let k = parse_rsa_public_key_der(&der).unwrap();
        assert_eq!(k.size, 128);
        assert_eq!(k.e, vec![0x01, 0x00, 0x01]); // 65537
        assert_eq!(k.n.bit_len(), 1024);
    }

    #[test]
    fn pkcs1_padding_layout_and_bounds() {
        let padded = pkcs1_pad(b"hi", 128, Some(&[0x01; 123])).unwrap();
        assert_eq!(padded.len(), 128);
        assert_eq!(&padded[..2], &[0x00, 0x02]);
        assert_eq!(&padded[125..], &[0x00, b'h', b'i']);
        assert!(pkcs1_pad(b"hi", 10, None).is_none());
        assert!(pkcs1_pad(&[0u8; 118], 128, None).is_none()); // 118 > 117
        // 随机 PS 非零
        let p = pkcs1_pad(b"x", 128, None).unwrap();
        assert_eq!(p.len(), 128);
        assert!(p[2..126].iter().all(|b| *b != 0));
    }

    #[test]
    fn rsa_encrypt_matches_python_pow_vector() {
        // 与 Python `pow(m, 65537, n)` 独立复算的向量（固定 PS=0x01*123，msg="hi"）。
        let padded = pkcs1_pad(b"hi", 128, Some(&[0x01; 123])).unwrap();
        let k = parse_rsa_public_key_der(
            &base64::engine::general_purpose::STANDARD
                .decode(TEST_SPKI)
                .unwrap(),
        )
        .unwrap();
        let m = BigUint::from_be_bytes(&padded);
        let c = m.mod_pow(&k.e, &k.n);
        let b64 = base64::engine::general_purpose::STANDARD.encode(c.to_be_bytes(k.size));
        assert_eq!(
            b64,
            "nnYiCvPVAtaZ2lrSjTFwG8HunGpGs9dcdqx9sfc7wB/6eolQdOiDe8Zo1aBXIoPdJue4cBTNsNr3VQJBmh0ahOWutLLGDpXaFiTugYxNmNsVY5oloBR5wYDtV7G8pcXNDJ04Zi2ligymuRRkpsOws5OAW32r+IB08frVOEFqS0Y="
        );
    }

    #[test]
    fn rsa_encrypt_b64_is_128_bytes_and_randomized() {
        let a = rsa_encrypt_b64(TEST_SPKI, b"random-seed").unwrap();
        let b = rsa_encrypt_b64(TEST_SPKI, b"random-seed").unwrap();
        let ra = base64::engine::general_purpose::STANDARD.decode(&a).unwrap();
        assert_eq!(ra.len(), 128);
        assert_ne!(a, b, "PKCS#1 v1.5 随机填充，两次密文应不同");
        assert!(rsa_encrypt_b64("not-base64!!", b"x").is_none());
        assert!(rsa_encrypt_b64("aGVsbG8=", b"x").is_none());
    }
}
