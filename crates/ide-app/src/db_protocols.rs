//! Pure-Rust native database wire protocol clients (zero extra external crates):
//! - PostgreSQL Wire Protocol v3.0 (trust, cleartext, MD5, SCRAM-SHA-256)
//! - MySQL / MariaDB Wire Protocol v10 (`mysql_native_password`, `caching_sha2_password` fast auth, AuthSwitch)
//! - MongoDB Wire Protocol `OP_MSG` (opcode 2013) + BSON codec + SCRAM-SHA-256
//! - ClickHouse native HTTP/1.1 `JSONCompact` client
//! - Shared zero-dependency crypto primitives (MD5, SHA-1, SHA-256, HMAC-SHA256, PBKDF2-HMAC-SHA256, Base64, SCRAM-SHA-256)

use crate::db_explorer::{DbQueryResult, ParsedDbUri};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ============================================================================
// Socket Helpers
// ============================================================================

pub fn connect_tcp(host: &str, port: u16, timeout_secs: u64) -> Result<TcpStream, String> {
    let addr_str = format!("{host}:{port}");
    let addrs: Vec<SocketAddr> = addr_str
        .to_socket_addrs()
        .map_err(|e| format!("Resolve {addr_str} failed: {e}"))?
        .collect();
    let mut last_err = format!("No socket address for {addr_str}");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, Duration::from_secs(timeout_secs)) {
            Ok(stream) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => last_err = format!("Connect {addr_str} failed: {e}"),
        }
    }
    Err(last_err)
}

/// Quick banner probe on a listening port (used for distinguishing MariaDB vs MySQL on local ports).
pub fn probe_mysql_greeting_banner(host: &str, port: u16) -> Option<String> {
    let addr_str = format!("{host}:{port}");
    let addr = addr_str.to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(120)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(180)));
    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).ok()?;
    let len = (hdr[0] as usize) | ((hdr[1] as usize) << 8) | ((hdr[2] as usize) << 16);
    if len < 4 || len > 4096 {
        return None;
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).ok()?;
    if buf[0] != 10 {
        return None;
    }
    let nul = buf[1..].iter().position(|&b| b == 0)?;
    Some(String::from_utf8_lossy(&buf[1..1 + nul]).to_string())
}

// ============================================================================
// Pure-Rust Crypto Primitives (MD5, SHA-1, SHA-256, HMAC, PBKDF2, Base64, SCRAM)
// ============================================================================

pub fn md5_digest(input: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = if i < 16 {
                ((b & c) | ((!b) & d), i)
            } else if i < 32 {
                ((d & b) | ((!d) & c), (5 * i + 1) % 16)
            } else if i < 48 {
                (b ^ c ^ d, (3 * i + 5) % 16)
            } else {
                (c ^ (b | (!d)), (7 * i) % 16)
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

pub fn md5_hex(input: &[u8]) -> String {
    let d = md5_digest(input);
    let mut s = String::with_capacity(32);
    for b in d {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn sha1_digest(input: &[u8]) -> [u8; 20] {
    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xefcdab89;
    let mut h2: u32 = 0x98badcfe;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xc3d2e1f0;

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdcu32),
                _ => (b ^ c ^ d, 0xca62c1d6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub fn sha256_digest(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let mut msg = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        let vals = [a, b, c, d, e, f, g, hh];
        for i in 0..8 {
            h[i] = h[i].wrapping_add(vals[i]);
        }
    }

    let mut out = [0u8; 32];
    for i in 0..8 {
        out[4 * i..4 * i + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256_digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = Vec::with_capacity(64 + data.len());
    let mut opad = Vec::with_capacity(64 + 32);
    for b in k_block {
        ipad.push(b ^ 0x36);
        opad.push(b ^ 0x5c);
    }
    ipad.extend_from_slice(data);
    let inner = sha256_digest(&ipad);
    opad.extend_from_slice(&inner);
    sha256_digest(&opad)
}

pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &salt_block);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for (o, x) in out.iter_mut().zip(u.iter()) {
            *o ^= *x;
        }
    }
    out
}

pub fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => 64,
            _ => return Err(format!("Invalid base64 byte: {b}")),
        };
        vals.push(v);
    }
    if vals.len() % 4 != 0 {
        return Err("Invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity(vals.len() / 4 * 3);
    for chunk in vals.chunks_exact(4) {
        let a = chunk[0] as u32;
        let b = chunk[1] as u32;
        let c = if chunk[2] == 64 { 0 } else { chunk[2] as u32 };
        let d = if chunk[3] == 64 { 0 } else { chunk[3] as u32 };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if chunk[2] != 64 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk[3] != 64 {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}

fn generate_scram_nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let seed = format!("{nanos:x}-{pid:x}-rust-ai-ide-scram");
    let digest = sha256_digest(seed.as_bytes());
    base64_encode(&digest[..18])
}

pub struct ScramSha256Client {
    client_nonce: String,
    client_first_bare: String,
    password: String,
    expected_server_sig: Option<[u8; 32]>,
}

impl ScramSha256Client {
    pub fn new(user: &str, password: &str) -> Self {
        let escaped_user = user.replace('=', "=3D").replace(',', "=2C");
        let client_nonce = generate_scram_nonce();
        let client_first_bare = format!("n={escaped_user},r={client_nonce}");
        Self {
            client_nonce,
            client_first_bare,
            password: password.to_string(),
            expected_server_sig: None,
        }
    }

    pub fn client_first_message(&self) -> String {
        format!("n,,{}", self.client_first_bare)
    }

    pub fn handle_server_first(&mut self, server_first: &str) -> Result<String, String> {
        let mut server_nonce = None;
        let mut salt_b64 = None;
        let mut iterations = None;
        for part in server_first.split(',') {
            if let Some(v) = part.strip_prefix("r=") {
                server_nonce = Some(v);
            } else if let Some(v) = part.strip_prefix("s=") {
                salt_b64 = Some(v);
            } else if let Some(v) = part.strip_prefix("i=") {
                iterations = v.parse::<u32>().ok();
            }
        }
        let server_nonce = server_nonce.ok_or("SCRAM: missing server nonce")?;
        if !server_nonce.starts_with(&self.client_nonce) {
            return Err("SCRAM: server nonce mismatch".to_string());
        }
        let salt = base64_decode(salt_b64.ok_or("SCRAM: missing salt")?)?;
        let iters = iterations.ok_or("SCRAM: missing iteration count")?;
        if iters == 0 || iters > 1_000_000 {
            return Err(format!("SCRAM: invalid iteration count {iters}"));
        }

        let salted_password = pbkdf2_hmac_sha256(self.password.as_bytes(), &salt, iters);
        let client_key = hmac_sha256(&salted_password, b"Client Key");
        let stored_key = sha256_digest(&client_key);
        let client_final_without_proof = format!("c=biws,r={server_nonce}");
        let auth_message = format!(
            "{},{server_first},{client_final_without_proof}",
            self.client_first_bare
        );
        let client_sig = hmac_sha256(&stored_key, auth_message.as_bytes());
        let mut client_proof = [0u8; 32];
        for i in 0..32 {
            client_proof[i] = client_key[i] ^ client_sig[i];
        }
        let server_key = hmac_sha256(&salted_password, b"Server Key");
        self.expected_server_sig = Some(hmac_sha256(&server_key, auth_message.as_bytes()));

        Ok(format!(
            "{client_final_without_proof},p={}",
            base64_encode(&client_proof)
        ))
    }

    pub fn verify_server_final(&self, server_final: &str) -> Result<(), String> {
        if let Some(err) = server_final.strip_prefix("e=") {
            return Err(format!("SCRAM server error: {err}"));
        }
        let v_b64 = server_final
            .split(',')
            .find_map(|p| p.strip_prefix("v="))
            .ok_or("SCRAM: missing server verifier")?;
        let got = base64_decode(v_b64)?;
        if let Some(expected) = self.expected_server_sig {
            if got.as_slice() != expected.as_slice() {
                return Err("SCRAM: server signature verification failed".to_string());
            }
        }
        Ok(())
    }
}

// ============================================================================
// 1. Pure-Rust PostgreSQL Wire Protocol v3.0 Client
// ============================================================================

fn pg_read_message(stream: &mut TcpStream) -> Result<(u8, Vec<u8>), String> {
    let mut hdr = [0u8; 5];
    stream
        .read_exact(&mut hdr)
        .map_err(|e| format!("PostgreSQL read header failed: {e}"))?;
    let tag = hdr[0];
    let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
    if len < 4 {
        return Err(format!("PostgreSQL invalid message length: {len}"));
    }
    let payload_len = (len - 4) as usize;
    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        stream
            .read_exact(&mut payload)
            .map_err(|e| format!("PostgreSQL read payload failed: {e}"))?;
    }
    Ok((tag, payload))
}

fn pg_write_message(stream: &mut TcpStream, tag: u8, payload: &[u8]) -> Result<(), String> {
    let len = (4 + payload.len()) as i32;
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.push(tag);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(payload);
    stream
        .write_all(&buf)
        .map_err(|e| format!("PostgreSQL write failed: {e}"))
}

fn pg_parse_error(payload: &[u8]) -> String {
    let mut severity = String::new();
    let mut code = String::new();
    let mut message = String::new();
    let mut detail = String::new();
    let mut i = 0usize;
    while i < payload.len() {
        let field_type = payload[i];
        i += 1;
        if field_type == 0 {
            break;
        }
        let end = payload[i..]
            .iter()
            .position(|&b| b == 0)
            .map(|p| i + p)
            .unwrap_or(payload.len());
        let val = String::from_utf8_lossy(&payload[i..end]).to_string();
        i = (end + 1).min(payload.len());
        match field_type {
            b'S' | b'V' if severity.is_empty() => severity = val,
            b'C' => code = val,
            b'M' => message = val,
            b'D' => detail = val,
            _ => {}
        }
    }
    let mut out = String::new();
    if !severity.is_empty() {
        out.push_str(&severity);
        if !code.is_empty() {
            out.push_str(&format!(" ({code})"));
        }
        out.push_str(": ");
    }
    out.push_str(&message);
    if !detail.is_empty() {
        out.push_str(&format!(" — {detail}"));
    }
    if out.is_empty() {
        "PostgreSQL error".to_string()
    } else {
        out
    }
}

pub fn execute_postgres_wire(
    parsed: &ParsedDbUri,
    query: &str,
    started: Instant,
) -> Result<DbQueryResult, String> {
    let mut stream = connect_tcp(&parsed.host, parsed.port, 4)?;
    let user = if parsed.user.is_empty() {
        "postgres"
    } else {
        parsed.user.as_str()
    };

    // StartupMessage: [len:4][proto 3.0 = 196608:4][key\0val\0...\0]
    let mut params = Vec::new();
    params.extend_from_slice(&196608i32.to_be_bytes());
    params.extend_from_slice(b"user\0");
    params.extend_from_slice(user.as_bytes());
    params.push(0);
    if !parsed.database.is_empty() {
        params.extend_from_slice(b"database\0");
        params.extend_from_slice(parsed.database.as_bytes());
        params.push(0);
    }
    params.extend_from_slice(b"client_encoding\0UTF8\0");
    params.push(0);

    let mut startup = Vec::with_capacity(4 + params.len());
    startup.extend_from_slice(&((4 + params.len()) as i32).to_be_bytes());
    startup.extend_from_slice(&params);
    stream
        .write_all(&startup)
        .map_err(|e| format!("PostgreSQL startup write failed: {e}"))?;

    // Authentication handshake until ReadyForQuery ('Z')
    let mut scram: Option<ScramSha256Client> = None;
    loop {
        let (tag, payload) = pg_read_message(&mut stream)?;
        match tag {
            b'R' => {
                if payload.len() < 4 {
                    return Err("PostgreSQL malformed auth message".to_string());
                }
                let auth_type = i32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                match auth_type {
                    0 => {} // AuthenticationOk
                    3 => {
                        // CleartextPassword
                        let mut p = parsed.password.as_bytes().to_vec();
                        p.push(0);
                        pg_write_message(&mut stream, b'p', &p)?;
                    }
                    5 => {
                        // MD5Password
                        if payload.len() < 8 {
                            return Err("PostgreSQL missing MD5 salt".to_string());
                        }
                        let salt = &payload[4..8];
                        let mut first_in = Vec::with_capacity(parsed.password.len() + user.len());
                        first_in.extend_from_slice(parsed.password.as_bytes());
                        first_in.extend_from_slice(user.as_bytes());
                        let inner = md5_hex(&first_in);
                        let mut second_in = Vec::with_capacity(inner.len() + 4);
                        second_in.extend_from_slice(inner.as_bytes());
                        second_in.extend_from_slice(salt);
                        let digest = format!("md5{}", md5_hex(&second_in));
                        let mut p = digest.into_bytes();
                        p.push(0);
                        pg_write_message(&mut stream, b'p', &p)?;
                    }
                    10 => {
                        // AuthenticationSASL
                        let mech_bytes = &payload[4..];
                        let mechs: Vec<&str> = mech_bytes
                            .split(|&b| b == 0)
                            .filter(|s| !s.is_empty())
                            .filter_map(|s| std::str::from_utf8(s).ok())
                            .collect();
                        if !mechs.iter().any(|m| *m == "SCRAM-SHA-256") {
                            return Err(format!(
                                "PostgreSQL unsupported SASL mechanisms: {}",
                                mechs.join(", ")
                            ));
                        }
                        let client = ScramSha256Client::new(user, &parsed.password);
                        let initial = client.client_first_message();
                        let mut p = Vec::new();
                        p.extend_from_slice(b"SCRAM-SHA-256\0");
                        p.extend_from_slice(&(initial.len() as i32).to_be_bytes());
                        p.extend_from_slice(initial.as_bytes());
                        scram = Some(client);
                        pg_write_message(&mut stream, b'p', &p)?;
                    }
                    11 => {
                        // AuthenticationSASLContinue
                        let server_first = String::from_utf8_lossy(&payload[4..]).to_string();
                        let client = scram
                            .as_mut()
                            .ok_or("PostgreSQL unexpected SASLContinue")?;
                        let client_final = client.handle_server_first(&server_first)?;
                        pg_write_message(&mut stream, b'p', client_final.as_bytes())?;
                    }
                    12 => {
                        // AuthenticationSASLFinal
                        let server_final = String::from_utf8_lossy(&payload[4..]).to_string();
                        if let Some(client) = scram.as_ref() {
                            client.verify_server_final(&server_final)?;
                        }
                    }
                    other => {
                        return Err(format!("PostgreSQL unsupported auth method: {other}"));
                    }
                }
            }
            b'Z' => break,
            b'E' => return Err(pg_parse_error(&payload)),
            b'S' | b'K' | b'N' => {} // ParameterStatus, BackendKeyData, NoticeResponse
            _ => {}
        }
    }

    // Send Simple Query ('Q')
    let mut q_payload = query.as_bytes().to_vec();
    q_payload.push(0);
    pg_write_message(&mut stream, b'Q', &q_payload)?;

    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut null_cells: Vec<Vec<bool>> = Vec::new();
    let mut affected_rows: Option<usize> = None;
    let mut query_error: Option<String> = None;
    let mut last_tag = String::new();

    loop {
        let (tag, payload) = pg_read_message(&mut stream)?;
        match tag {
            b'T' => {
                // RowDescription
                columns.clear();
                rows.clear();
                null_cells.clear();
                if payload.len() >= 2 {
                    let count = u16::from_be_bytes([payload[0], payload[1]]) as usize;
                    let mut pos = 2usize;
                    for _ in 0..count {
                        let end = payload[pos..]
                            .iter()
                            .position(|&b| b == 0)
                            .map(|p| pos + p)
                            .unwrap_or(payload.len());
                        columns.push(String::from_utf8_lossy(&payload[pos..end]).to_string());
                        pos = (end + 1 + 18).min(payload.len());
                    }
                }
            }
            b'D' => {
                // DataRow
                if payload.len() >= 2 {
                    let count = u16::from_be_bytes([payload[0], payload[1]]) as usize;
                    let mut pos = 2usize;
                    let mut row = Vec::with_capacity(count);
                    let mut nulls = Vec::with_capacity(count);
                    for _ in 0..count {
                        if pos + 4 > payload.len() {
                            break;
                        }
                        let len = i32::from_be_bytes([
                            payload[pos],
                            payload[pos + 1],
                            payload[pos + 2],
                            payload[pos + 3],
                        ]);
                        pos += 4;
                        if len < 0 {
                            row.push("NULL".to_string());
                            nulls.push(true);
                        } else {
                            let ulen = len as usize;
                            let end = (pos + ulen).min(payload.len());
                            row.push(String::from_utf8_lossy(&payload[pos..end]).to_string());
                            nulls.push(false);
                            pos = end;
                        }
                    }
                    rows.push(row);
                    null_cells.push(nulls);
                }
            }
            b'C' => {
                let end = payload.iter().position(|&b| b == 0).unwrap_or(payload.len());
                last_tag = String::from_utf8_lossy(&payload[..end]).to_string();
                if let Some(n) = last_tag
                    .split_whitespace()
                    .last()
                    .and_then(|s| s.parse::<usize>().ok())
                {
                    affected_rows = Some(n);
                }
            }
            b'E' => {
                query_error = Some(pg_parse_error(&payload));
            }
            b'Z' => break,
            _ => {}
        }
    }

    let _ = pg_write_message(&mut stream, b'X', &[]);
    let elapsed = started.elapsed().as_millis() as u64;

    if let Some(err) = query_error {
        return Ok(DbQueryResult {
            duration_ms: elapsed,
            error: Some(err),
            ..Default::default()
        });
    }

    let count = rows.len();
    let msg = if columns.is_empty() {
        if last_tag.is_empty() {
            format!("OK ({elapsed}ms)")
        } else {
            format!("{last_tag} ({elapsed}ms)")
        }
    } else {
        format!("{count} row(s) returned in {elapsed}ms")
    };
    Ok(DbQueryResult {
        columns,
        rows,
        null_cells,
        duration_ms: elapsed,
        affected_rows: affected_rows.or(Some(count)),
        status_message: msg,
        error: None,
    })
}

// ============================================================================
// 2. Pure-Rust MySQL / MariaDB Wire Protocol v10 Client
// ============================================================================

fn mysql_read_packet(stream: &mut TcpStream) -> Result<(u8, Vec<u8>), String> {
    let mut full = Vec::new();
    let mut last_seq;
    loop {
        let mut hdr = [0u8; 4];
        stream
            .read_exact(&mut hdr)
            .map_err(|e| format!("MySQL read header failed: {e}"))?;
        let len = (hdr[0] as usize) | ((hdr[1] as usize) << 8) | ((hdr[2] as usize) << 16);
        last_seq = hdr[3];
        let start = full.len();
        full.resize(start + len, 0);
        if len > 0 {
            stream
                .read_exact(&mut full[start..])
                .map_err(|e| format!("MySQL read payload failed: {e}"))?;
        }
        if len < 0xFF_FFFF {
            break;
        }
    }
    Ok((last_seq, full))
}

fn mysql_write_packet(stream: &mut TcpStream, seq_id: u8, payload: &[u8]) -> Result<(), String> {
    let len = payload.len();
    let mut hdr = [
        (len & 0xff) as u8,
        ((len >> 8) & 0xff) as u8,
        ((len >> 16) & 0xff) as u8,
        seq_id,
    ];
    if len >= 0xFF_FFFF {
        hdr[0] = 0xff;
        hdr[1] = 0xff;
        hdr[2] = 0xff;
    }
    stream
        .write_all(&hdr)
        .and_then(|_| stream.write_all(payload))
        .map_err(|e| format!("MySQL write failed: {e}"))
}

fn mysql_read_lenenc_int(data: &[u8], pos: &mut usize) -> Option<u64> {
    let first = *data.get(*pos)?;
    *pos += 1;
    match first {
        0..=0xfa => Some(first as u64),
        0xfc => {
            if *pos + 2 > data.len() {
                return None;
            }
            let v = u16::from_le_bytes([data[*pos], data[*pos + 1]]) as u64;
            *pos += 2;
            Some(v)
        }
        0xfd => {
            if *pos + 3 > data.len() {
                return None;
            }
            let v = (data[*pos] as u64)
                | ((data[*pos + 1] as u64) << 8)
                | ((data[*pos + 2] as u64) << 16);
            *pos += 3;
            Some(v)
        }
        0xfe => {
            if *pos + 8 > data.len() {
                return None;
            }
            let v = u64::from_le_bytes([
                data[*pos],
                data[*pos + 1],
                data[*pos + 2],
                data[*pos + 3],
                data[*pos + 4],
                data[*pos + 5],
                data[*pos + 6],
                data[*pos + 7],
            ]);
            *pos += 8;
            Some(v)
        }
        _ => None,
    }
}

fn mysql_read_lenenc_str(data: &[u8], pos: &mut usize) -> Option<String> {
    let len = mysql_read_lenenc_int(data, pos)? as usize;
    let end = (*pos + len).min(data.len());
    let s = String::from_utf8_lossy(&data[*pos..end]).to_string();
    *pos = end;
    Some(s)
}

fn mysql_parse_err_packet(payload: &[u8]) -> String {
    if payload.len() < 3 {
        return "MySQL error".to_string();
    }
    let code = u16::from_le_bytes([payload[1], payload[2]]);
    let rest = &payload[3..];
    let msg = if rest.starts_with(b"#") && rest.len() >= 6 {
        let state = String::from_utf8_lossy(&rest[1..6]);
        let body = String::from_utf8_lossy(&rest[6..]);
        format!("ERROR {code} ({state}): {body}")
    } else {
        format!("ERROR {code}: {}", String::from_utf8_lossy(rest))
    };
    msg
}

fn mysql_native_scramble(password: &str, salt: &[u8]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let stage1 = sha1_digest(password.as_bytes());
    let stage2 = sha1_digest(&stage1);
    let mut combined = Vec::with_capacity(salt.len() + 20);
    combined.extend_from_slice(salt);
    combined.extend_from_slice(&stage2);
    let mask = sha1_digest(&combined);
    let mut out = vec![0u8; 20];
    for i in 0..20 {
        out[i] = stage1[i] ^ mask[i];
    }
    out
}

fn mysql_caching_sha2_scramble(password: &str, salt: &[u8]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let stage1 = sha256_digest(password.as_bytes());
    let stage2 = sha256_digest(&stage1);
    let mut combined = Vec::with_capacity(32 + salt.len());
    combined.extend_from_slice(&stage2);
    combined.extend_from_slice(salt);
    let mask = sha256_digest(&combined);
    let mut out = vec![0u8; 32];
    for i in 0..32 {
        out[i] = stage1[i] ^ mask[i];
    }
    out
}

fn mysql_compute_auth_response(plugin: &str, password: &str, salt: &[u8]) -> Vec<u8> {
    if plugin == "caching_sha2_password" {
        mysql_caching_sha2_scramble(password, salt)
    } else {
        mysql_native_scramble(password, salt)
    }
}

pub fn execute_mysql_wire(
    parsed: &ParsedDbUri,
    query: &str,
    started: Instant,
) -> Result<DbQueryResult, String> {
    let mut stream = connect_tcp(&parsed.host, parsed.port, 4)?;
    let (seq, handshake) = mysql_read_packet(&mut stream)?;
    if handshake.is_empty() {
        return Err("MySQL empty handshake packet".to_string());
    }
    if handshake[0] == 0xff {
        return Err(mysql_parse_err_packet(&handshake));
    }
    if handshake[0] != 10 {
        return Err(format!("MySQL unsupported protocol version: {}", handshake[0]));
    }

    let mut pos = 1usize;
    let ver_end = handshake[pos..]
        .iter()
        .position(|&b| b == 0)
        .ok_or("MySQL malformed handshake version")?;
    pos += ver_end + 1;
    if pos + 4 + 8 + 1 + 2 > handshake.len() {
        return Err("MySQL truncated handshake packet".to_string());
    }
    pos += 4; // connection_id
    let mut salt = handshake[pos..pos + 8].to_vec();
    pos += 8 + 1; // salt1 + filler
    let cap_low = u16::from_le_bytes([handshake[pos], handshake[pos + 1]]) as u32;
    pos += 2;

    let mut caps = cap_low;
    let mut auth_data_len = 0usize;
    if pos + 1 + 2 + 2 + 1 + 10 <= handshake.len() {
        pos += 1 + 2; // charset + status_flags
        let cap_high = u16::from_le_bytes([handshake[pos], handshake[pos + 1]]) as u32;
        caps |= cap_high << 16;
        pos += 2;
        auth_data_len = handshake[pos] as usize;
        pos += 1 + 10; // auth_len + reserved
    }
    if (caps & 0x0000_8000) != 0 && pos < handshake.len() {
        let len2 = auth_data_len.saturating_sub(8).max(13);
        let end2 = (pos + len2).min(handshake.len());
        let part2 = &handshake[pos..end2];
        let trimmed = part2.strip_suffix(&[0]).unwrap_or(part2);
        salt.extend_from_slice(trimmed);
        pos = end2;
    }
    if salt.len() > 20 {
        salt.truncate(20);
    }
    let mut auth_plugin = "mysql_native_password".to_string();
    if (caps & 0x0008_0000) != 0 && pos < handshake.len() {
        let end = handshake[pos..]
            .iter()
            .position(|&b| b == 0)
            .map(|p| pos + p)
            .unwrap_or(handshake.len());
        let name = String::from_utf8_lossy(&handshake[pos..end]).to_string();
        if !name.is_empty() {
            auth_plugin = name;
        }
    }

    let user = if parsed.user.is_empty() {
        "root"
    } else {
        parsed.user.as_str()
    };

    let mut client_caps: u32 = 0x0000_0001 // CLIENT_LONG_PASSWORD
        | 0x0000_0200 // CLIENT_PROTOCOL_41
        | 0x0000_8000 // CLIENT_SECURE_CONNECTION
        | 0x0001_0000 // CLIENT_MULTI_STATEMENTS
        | 0x0002_0000 // CLIENT_MULTI_RESULTS
        | 0x0008_0000; // CLIENT_PLUGIN_AUTH
    if !parsed.database.is_empty() {
        client_caps |= 0x0000_0008; // CLIENT_CONNECT_WITH_DB
    }

    let auth_resp = mysql_compute_auth_response(&auth_plugin, &parsed.password, &salt);
    let mut resp = Vec::with_capacity(128);
    resp.extend_from_slice(&client_caps.to_le_bytes());
    resp.extend_from_slice(&16_777_216u32.to_le_bytes());
    resp.push(45); // utf8mb4_general_ci
    resp.extend_from_slice(&[0u8; 23]);
    resp.extend_from_slice(user.as_bytes());
    resp.push(0);
    resp.push(auth_resp.len() as u8);
    resp.extend_from_slice(&auth_resp);
    if !parsed.database.is_empty() {
        resp.extend_from_slice(parsed.database.as_bytes());
        resp.push(0);
    }
    resp.extend_from_slice(auth_plugin.as_bytes());
    resp.push(0);

    mysql_write_packet(&mut stream, seq.wrapping_add(1), &resp)?;

    // Auth response loop
    loop {
        let (rseq, pkt) = mysql_read_packet(&mut stream)?;
        if pkt.is_empty() {
            return Err("MySQL empty auth reply".to_string());
        }
        match pkt[0] {
            0x00 => break, // OK
            0xff => return Err(mysql_parse_err_packet(&pkt)),
            0xfe => {
                // AuthSwitchRequest
                let rest = &pkt[1..];
                let nul = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
                let new_plugin = String::from_utf8_lossy(&rest[..nul]).to_string();
                let new_salt_raw = if nul + 1 < rest.len() {
                    &rest[nul + 1..]
                } else {
                    &[]
                };
                let new_salt = new_salt_raw.strip_suffix(&[0]).unwrap_or(new_salt_raw);
                let switch_resp =
                    mysql_compute_auth_response(&new_plugin, &parsed.password, new_salt);
                mysql_write_packet(&mut stream, rseq.wrapping_add(1), &switch_resp)?;
            }
            0x01 => {
                // AuthMoreData for caching_sha2_password
                if pkt.len() >= 2 && pkt[1] == 0x03 {
                    // Fast auth success; read following OK packet
                    continue;
                }
                // 0x04 = full auth required (needs TLS or RSA key exchange)
                return Err(
                    "MySQL caching_sha2_password full auth requires TLS/RSA (fallback to CLI/Docker)"
                        .to_string(),
                );
            }
            other => {
                return Err(format!("MySQL unexpected auth packet 0x{other:02x}"));
            }
        }
    }

    // Send COM_QUERY (0x03)
    let mut cmd_buf = Vec::with_capacity(1 + query.len());
    cmd_buf.push(0x03);
    cmd_buf.extend_from_slice(query.as_bytes());
    mysql_write_packet(&mut stream, 0, &cmd_buf)?;

    let (_, first) = mysql_read_packet(&mut stream)?;
    let elapsed = started.elapsed().as_millis() as u64;
    if first.is_empty() {
        return Err("MySQL empty query response".to_string());
    }
    if first[0] == 0xff {
        let _ = mysql_write_packet(&mut stream, 0, &[0x01]);
        return Ok(DbQueryResult {
            duration_ms: elapsed,
            error: Some(mysql_parse_err_packet(&first)),
            ..Default::default()
        });
    }
    if first[0] == 0x00 {
        let mut p = 1usize;
        let affected = mysql_read_lenenc_int(&first, &mut p).unwrap_or(0) as usize;
        let _ = mysql_write_packet(&mut stream, 0, &[0x01]);
        return Ok(DbQueryResult {
            duration_ms: elapsed,
            affected_rows: Some(affected),
            status_message: format!("OK ({affected} row(s) affected in {elapsed}ms)"),
            ..Default::default()
        });
    }

    // ResultSet: first packet is column_count
    let mut p = 0usize;
    let col_count = mysql_read_lenenc_int(&first, &mut p).unwrap_or(0) as usize;
    let mut columns = Vec::with_capacity(col_count);
    for _ in 0..col_count {
        let (_, col_pkt) = mysql_read_packet(&mut stream)?;
        let mut cp = 0usize;
        let _catalog = mysql_read_lenenc_str(&col_pkt, &mut cp);
        let _schema = mysql_read_lenenc_str(&col_pkt, &mut cp);
        let _table = mysql_read_lenenc_str(&col_pkt, &mut cp);
        let _org_table = mysql_read_lenenc_str(&col_pkt, &mut cp);
        let name = mysql_read_lenenc_str(&col_pkt, &mut cp).unwrap_or_default();
        columns.push(name);
    }

    // Read EOF packet after column definitions
    let (_, eof_pkt) = mysql_read_packet(&mut stream)?;
    if !eof_pkt.is_empty() && eof_pkt[0] == 0xff {
        let _ = mysql_write_packet(&mut stream, 0, &[0x01]);
        return Ok(DbQueryResult {
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some(mysql_parse_err_packet(&eof_pkt)),
            ..Default::default()
        });
    }

    // Read data rows until EOF (0xfe && len < 9) or ERR (0xff)
    let mut rows = Vec::new();
    let mut null_cells = Vec::new();
    loop {
        let (_, rpkt) = mysql_read_packet(&mut stream)?;
        if rpkt.is_empty() {
            break;
        }
        if rpkt[0] == 0xfe && rpkt.len() < 9 {
            break;
        }
        if rpkt[0] == 0xff {
            let _ = mysql_write_packet(&mut stream, 0, &[0x01]);
            return Ok(DbQueryResult {
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(mysql_parse_err_packet(&rpkt)),
                ..Default::default()
            });
        }
        let mut rp = 0usize;
        let mut row = Vec::with_capacity(col_count);
        let mut nulls = Vec::with_capacity(col_count);
        for _ in 0..col_count {
            if rp >= rpkt.len() {
                row.push(String::new());
                nulls.push(false);
                continue;
            }
            if rpkt[rp] == 0xfb {
                rp += 1;
                row.push("NULL".to_string());
                nulls.push(true);
            } else {
                let s = mysql_read_lenenc_str(&rpkt, &mut rp).unwrap_or_default();
                row.push(s);
                nulls.push(false);
            }
        }
        rows.push(row);
        null_cells.push(nulls);
    }

    let _ = mysql_write_packet(&mut stream, 0, &[0x01]);
    let elapsed = started.elapsed().as_millis() as u64;
    let count = rows.len();
    Ok(DbQueryResult {
        columns,
        rows,
        null_cells,
        duration_ms: elapsed,
        affected_rows: Some(count),
        status_message: format!("{count} row(s) returned in {elapsed}ms"),
        error: None,
    })
}

// ============================================================================
// 3. Pure-Rust MongoDB Wire Protocol (`OP_MSG` 2013) + BSON Codec
// ============================================================================

#[derive(Debug, Clone)]
pub enum BsonVal {
    Double(f64),
    Str(String),
    Doc(Vec<(String, BsonVal)>),
    Array(Vec<BsonVal>),
    Binary(u8, Vec<u8>),
    ObjectId([u8; 12]),
    Bool(bool),
    DateTime(i64),
    Null,
    Int32(i32),
    Int64(i64),
}

impl BsonVal {
    pub fn doc_get(&self, key: &str) -> Option<&BsonVal> {
        if let Self::Doc(fields) = self {
            fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
        } else {
            None
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int32(v) => Some(*v as i64),
            Self::Int64(v) => Some(*v),
            Self::Double(v) => Some(*v as i64),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Double(v) => Some(*v),
            Self::Int32(v) => Some(*v as f64),
            Self::Int64(v) => Some(*v as f64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Double(v) => serde_json::Number::from_f64(*v)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            Self::Str(s) => serde_json::Value::String(s.clone()),
            Self::Doc(fields) => {
                let mut map = serde_json::Map::new();
                for (k, v) in fields {
                    map.insert(k.clone(), v.to_json());
                }
                serde_json::Value::Object(map)
            }
            Self::Array(items) => {
                serde_json::Value::Array(items.iter().map(|i| i.to_json()).collect())
            }
            Self::Binary(_, bytes) => serde_json::Value::String(base64_encode(bytes)),
            Self::ObjectId(oid) => {
                let mut hex = String::with_capacity(24);
                for b in oid {
                    hex.push_str(&format!("{b:02x}"));
                }
                serde_json::Value::String(hex)
            }
            Self::Bool(b) => serde_json::Value::Bool(*b),
            Self::DateTime(ms) => serde_json::Value::String(format!("ISODate({ms})")),
            Self::Null => serde_json::Value::Null,
            Self::Int32(v) => serde_json::Value::Number((*v).into()),
            Self::Int64(v) => serde_json::Value::Number((*v).into()),
        }
    }

    pub fn to_cell_string(&self) -> (String, bool) {
        match self {
            Self::Null => ("NULL".to_string(), true),
            Self::Str(s) => (s.clone(), false),
            Self::Int32(v) => (v.to_string(), false),
            Self::Int64(v) => (v.to_string(), false),
            Self::Double(v) => (v.to_string(), false),
            Self::Bool(b) => (b.to_string(), false),
            Self::ObjectId(oid) => {
                let mut hex = String::with_capacity(24);
                for b in oid {
                    hex.push_str(&format!("{b:02x}"));
                }
                (hex, false)
            }
            Self::DateTime(ms) => (format!("{ms}"), false),
            Self::Binary(_, bytes) => (base64_encode(bytes), false),
            Self::Doc(_) | Self::Array(_) => (self.to_json().to_string(), false),
        }
    }

    pub fn bson_type_name(&self) -> &'static str {
        match self {
            Self::Double(_) => "double",
            Self::Str(_) => "string",
            Self::Doc(_) => "object",
            Self::Array(_) => "array",
            Self::Binary(_, _) => "binData",
            Self::ObjectId(_) => "objectId",
            Self::Bool(_) => "bool",
            Self::DateTime(_) => "date",
            Self::Null => "null",
            Self::Int32(_) => "int32",
            Self::Int64(_) => "int64",
        }
    }

    pub fn from_json(v: &serde_json::Value) -> Self {
        match v {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    if let Ok(i32v) = i32::try_from(i) {
                        Self::Int32(i32v)
                    } else {
                        Self::Int64(i)
                    }
                } else {
                    Self::Double(n.as_f64().unwrap_or(0.0))
                }
            }
            serde_json::Value::String(s) => Self::Str(s.clone()),
            serde_json::Value::Array(arr) => Self::Array(arr.iter().map(Self::from_json).collect()),
            serde_json::Value::Object(map) => Self::Doc(
                map.iter()
                    .map(|(k, val)| (k.clone(), Self::from_json(val)))
                    .collect(),
            ),
        }
    }
}

pub fn encode_bson_doc(fields: &[(String, BsonVal)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (k, v) in fields {
        encode_bson_elem(&mut body, k, v);
    }
    body.push(0x00);
    let total_len = (4 + body.len()) as i32;
    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn encode_bson_elem(out: &mut Vec<u8>, key: &str, val: &BsonVal) {
    match val {
        BsonVal::Double(v) => {
            out.push(0x01);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            out.extend_from_slice(&v.to_le_bytes());
        }
        BsonVal::Str(s) => {
            out.push(0x02);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            out.extend_from_slice(&((s.len() + 1) as i32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
            out.push(0);
        }
        BsonVal::Doc(fields) => {
            out.push(0x03);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            out.extend_from_slice(&encode_bson_doc(fields));
        }
        BsonVal::Array(items) => {
            out.push(0x04);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            let indexed: Vec<(String, BsonVal)> = items
                .iter()
                .enumerate()
                .map(|(i, v)| (i.to_string(), v.clone()))
                .collect();
            out.extend_from_slice(&encode_bson_doc(&indexed));
        }
        BsonVal::Binary(subtype, bytes) => {
            out.push(0x05);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            out.extend_from_slice(&(bytes.len() as i32).to_le_bytes());
            out.push(*subtype);
            out.extend_from_slice(bytes);
        }
        BsonVal::ObjectId(oid) => {
            out.push(0x07);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            out.extend_from_slice(oid);
        }
        BsonVal::Bool(b) => {
            out.push(0x08);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            out.push(if *b { 1 } else { 0 });
        }
        BsonVal::DateTime(ms) => {
            out.push(0x09);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            out.extend_from_slice(&ms.to_le_bytes());
        }
        BsonVal::Null => {
            out.push(0x0a);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
        }
        BsonVal::Int32(v) => {
            out.push(0x10);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            out.extend_from_slice(&v.to_le_bytes());
        }
        BsonVal::Int64(v) => {
            out.push(0x12);
            out.extend_from_slice(key.as_bytes());
            out.push(0);
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
}

pub fn decode_bson_doc(data: &[u8]) -> Result<(BsonVal, usize), String> {
    if data.len() < 5 {
        return Err("BSON document too short".to_string());
    }
    let doc_len = i32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if doc_len < 5 || doc_len > data.len() {
        return Err(format!("BSON invalid doc length {doc_len}"));
    }
    let mut pos = 4usize;
    let mut fields = Vec::new();
    while pos + 1 < doc_len {
        let etype = data[pos];
        pos += 1;
        if etype == 0x00 {
            break;
        }
        let k_end = data[pos..doc_len]
            .iter()
            .position(|&b| b == 0)
            .map(|p| pos + p)
            .ok_or("BSON unterminated key")?;
        let key = String::from_utf8_lossy(&data[pos..k_end]).to_string();
        pos = k_end + 1;

        let val = match etype {
            0x01 => {
                if pos + 8 > doc_len {
                    return Err("BSON truncated double".to_string());
                }
                let v = f64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
                pos += 8;
                BsonVal::Double(v)
            }
            0x02 | 0x0d | 0x0e => {
                if pos + 4 > doc_len {
                    return Err("BSON truncated string".to_string());
                }
                let slen = i32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
                pos += 4;
                if slen == 0 || pos + slen > doc_len {
                    return Err("BSON invalid string length".to_string());
                }
                let s = String::from_utf8_lossy(&data[pos..pos + slen - 1]).to_string();
                pos += slen;
                BsonVal::Str(s)
            }
            0x03 => {
                let (sub, used) = decode_bson_doc(&data[pos..doc_len])?;
                pos += used;
                sub
            }
            0x04 => {
                let (sub, used) = decode_bson_doc(&data[pos..doc_len])?;
                pos += used;
                if let BsonVal::Doc(items) = sub {
                    BsonVal::Array(items.into_iter().map(|(_, v)| v).collect())
                } else {
                    BsonVal::Array(Vec::new())
                }
            }
            0x05 => {
                if pos + 5 > doc_len {
                    return Err("BSON truncated binary".to_string());
                }
                let blen = i32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
                let subtype = data[pos + 4];
                pos += 5;
                if pos + blen > doc_len {
                    return Err("BSON binary out of bounds".to_string());
                }
                let bytes = data[pos..pos + blen].to_vec();
                pos += blen;
                BsonVal::Binary(subtype, bytes)
            }
            0x06 | 0x0a | 0x7f | 0xff => BsonVal::Null,
            0x07 => {
                if pos + 12 > doc_len {
                    return Err("BSON truncated ObjectId".to_string());
                }
                let oid: [u8; 12] = data[pos..pos + 12].try_into().unwrap();
                pos += 12;
                BsonVal::ObjectId(oid)
            }
            0x08 => {
                if pos + 1 > doc_len {
                    return Err("BSON truncated bool".to_string());
                }
                let b = data[pos] != 0;
                pos += 1;
                BsonVal::Bool(b)
            }
            0x09 => {
                if pos + 8 > doc_len {
                    return Err("BSON truncated datetime".to_string());
                }
                let ms = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
                pos += 8;
                BsonVal::DateTime(ms)
            }
            0x0b => {
                // RegEx: two cstrings
                let e1 = data[pos..doc_len]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| pos + p)
                    .ok_or("BSON regex pat")?;
                let pat = String::from_utf8_lossy(&data[pos..e1]).to_string();
                pos = e1 + 1;
                let e2 = data[pos..doc_len]
                    .iter()
                    .position(|&b| b == 0)
                    .map(|p| pos + p)
                    .ok_or("BSON regex opts")?;
                let opts = String::from_utf8_lossy(&data[pos..e2]).to_string();
                pos = e2 + 1;
                BsonVal::Str(format!("/{pat}/{opts}"))
            }
            0x10 => {
                if pos + 4 > doc_len {
                    return Err("BSON truncated int32".to_string());
                }
                let v = i32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
                pos += 4;
                BsonVal::Int32(v)
            }
            0x11 => {
                // Timestamp (u64)
                if pos + 8 > doc_len {
                    return Err("BSON truncated timestamp".to_string());
                }
                let v = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
                pos += 8;
                BsonVal::Int64(v)
            }
            0x12 => {
                if pos + 8 > doc_len {
                    return Err("BSON truncated int64".to_string());
                }
                let v = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
                pos += 8;
                BsonVal::Int64(v)
            }
            0x13 => {
                // Decimal128 (16 bytes)
                if pos + 16 > doc_len {
                    return Err("BSON truncated decimal128".to_string());
                }
                let mut hex = String::with_capacity(32);
                for b in &data[pos..pos + 16] {
                    hex.push_str(&format!("{b:02x}"));
                }
                pos += 16;
                BsonVal::Str(format!("Decimal128(0x{hex})"))
            }
            other => {
                return Err(format!("BSON unsupported element type 0x{other:02x}"));
            }
        };
        fields.push((key, val));
    }
    Ok((BsonVal::Doc(fields), doc_len))
}

fn mongo_send_op_msg(
    stream: &mut TcpStream,
    req_id: i32,
    fields: &[(String, BsonVal)],
) -> Result<BsonVal, String> {
    let doc_bytes = encode_bson_doc(fields);
    let total_len = (16 + 4 + 1 + doc_bytes.len()) as i32;
    let mut pkt = Vec::with_capacity(total_len as usize);
    pkt.extend_from_slice(&total_len.to_le_bytes());
    pkt.extend_from_slice(&req_id.to_le_bytes());
    pkt.extend_from_slice(&0i32.to_le_bytes());
    pkt.extend_from_slice(&2013i32.to_le_bytes()); // OP_MSG
    pkt.extend_from_slice(&0u32.to_le_bytes()); // flagBits
    pkt.push(0u8); // section kind 0 (body)
    pkt.extend_from_slice(&doc_bytes);

    stream
        .write_all(&pkt)
        .map_err(|e| format!("MongoDB write failed: {e}"))?;

    let mut hdr = [0u8; 16];
    stream
        .read_exact(&mut hdr)
        .map_err(|e| format!("MongoDB read header failed: {e}"))?;
    let resp_len = i32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    let op_code = i32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    if resp_len < 22 || resp_len > 64 * 1024 * 1024 {
        return Err(format!("MongoDB invalid response length {resp_len}"));
    }
    let mut body = vec![0u8; resp_len - 16];
    stream
        .read_exact(&mut body)
        .map_err(|e| format!("MongoDB read body failed: {e}"))?;
    if op_code != 2013 {
        return Err(format!("MongoDB unexpected opCode {op_code}"));
    }
    if body.len() < 6 || body[4] != 0 {
        return Err("MongoDB malformed OP_MSG body".to_string());
    }
    let (doc, _) = decode_bson_doc(&body[5..])?;
    Ok(doc)
}

fn mongo_check_ok(doc: &BsonVal) -> Result<(), String> {
    let ok = doc.doc_get("ok").and_then(|v| v.as_f64()).unwrap_or(0.0);
    if ok >= 0.5 {
        Ok(())
    } else {
        let errmsg = doc
            .doc_get("errmsg")
            .and_then(|v| v.as_str())
            .unwrap_or("MongoDB command failed");
        let code = doc.doc_get("code").and_then(|v| v.as_i64()).unwrap_or(0);
        Err(format!("MongoDB error ({code}): {errmsg}"))
    }
}

fn extract_uri_query_param(target: &str, key: &str) -> Option<String> {
    let (_, q) = target.split_once('?')?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k.eq_ignore_ascii_case(key) && !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

pub fn run_mongodb_command(
    target: &str,
    parsed: &ParsedDbUri,
    mut cmd_fields: Vec<(String, BsonVal)>,
) -> Result<BsonVal, String> {
    let mut stream = connect_tcp(&parsed.host, parsed.port, 4)?;
    let mut req_id = 1i32;

    // Optional SCRAM-SHA-256 auth
    if !parsed.user.is_empty() {
        let auth_db = extract_uri_query_param(target, "authSource")
            .unwrap_or_else(|| "admin".to_string());
        let mut scram = ScramSha256Client::new(&parsed.user, &parsed.password);
        let first_msg = scram.client_first_message().into_bytes();
        let r1 = mongo_send_op_msg(
            &mut stream,
            req_id,
            &[
                ("saslStart".to_string(), BsonVal::Int32(1)),
                ("mechanism".to_string(), BsonVal::Str("SCRAM-SHA-256".to_string())),
                ("payload".to_string(), BsonVal::Binary(0, first_msg)),
                ("$db".to_string(), BsonVal::Str(auth_db.clone())),
            ],
        )?;
        req_id += 1;
        mongo_check_ok(&r1)?;
        let conv_id = r1
            .doc_get("conversationId")
            .and_then(|v| v.as_i64())
            .unwrap_or(1) as i32;
        let server_first_bytes = match r1.doc_get("payload") {
            Some(BsonVal::Binary(_, b)) => b.clone(),
            _ => return Err("MongoDB SCRAM missing server first payload".to_string()),
        };
        let server_first = String::from_utf8_lossy(&server_first_bytes).to_string();
        let client_final = scram.handle_server_first(&server_first)?.into_bytes();

        let r2 = mongo_send_op_msg(
            &mut stream,
            req_id,
            &[
                ("saslContinue".to_string(), BsonVal::Int32(1)),
                ("conversationId".to_string(), BsonVal::Int32(conv_id)),
                ("payload".to_string(), BsonVal::Binary(0, client_final)),
                ("$db".to_string(), BsonVal::Str(auth_db.clone())),
            ],
        )?;
        req_id += 1;
        mongo_check_ok(&r2)?;
        if let Some(BsonVal::Binary(_, sf)) = r2.doc_get("payload") {
            let sf_str = String::from_utf8_lossy(sf);
            scram.verify_server_final(&sf_str)?;
        }
        let done = r2.doc_get("done").and_then(|v| v.as_bool()).unwrap_or(false);
        if !done {
            let r3 = mongo_send_op_msg(
                &mut stream,
                req_id,
                &[
                    ("saslContinue".to_string(), BsonVal::Int32(1)),
                    ("conversationId".to_string(), BsonVal::Int32(conv_id)),
                    ("payload".to_string(), BsonVal::Binary(0, Vec::new())),
                    ("$db".to_string(), BsonVal::Str(auth_db)),
                ],
            )?;
            req_id += 1;
            mongo_check_ok(&r3)?;
        }
    }

    if !cmd_fields.iter().any(|(k, _)| k == "$db") {
        let db = if parsed.database.is_empty() {
            "admin".to_string()
        } else {
            parsed.database.clone()
        };
        cmd_fields.push(("$db".to_string(), BsonVal::Str(db)));
    }
    let resp = mongo_send_op_msg(&mut stream, req_id, &cmd_fields)?;
    mongo_check_ok(&resp)?;
    Ok(resp)
}

pub fn mongodb_docs_to_result(docs: &[BsonVal], started: Instant, label: &str) -> DbQueryResult {
    let mut col_set: BTreeSet<String> = BTreeSet::new();
    let mut has_id = false;
    for doc in docs {
        if let BsonVal::Doc(fields) = doc {
            for (k, _) in fields {
                if k == "_id" {
                    has_id = true;
                } else {
                    col_set.insert(k.clone());
                }
            }
        }
    }
    let mut columns = Vec::new();
    if has_id {
        columns.push("_id".to_string());
    }
    columns.extend(col_set);

    let mut rows = Vec::with_capacity(docs.len());
    let mut null_cells = Vec::with_capacity(docs.len());
    for doc in docs {
        let mut row = Vec::with_capacity(columns.len());
        let mut nulls = Vec::with_capacity(columns.len());
        for col in &columns {
            if let Some(val) = doc.doc_get(col) {
                let (s, is_null) = val.to_cell_string();
                row.push(s);
                nulls.push(is_null);
            } else {
                row.push("NULL".to_string());
                nulls.push(true);
            }
        }
        rows.push(row);
        null_cells.push(nulls);
    }
    let elapsed = started.elapsed().as_millis() as u64;
    let count = rows.len();
    DbQueryResult {
        columns,
        rows,
        null_cells,
        duration_ms: elapsed,
        affected_rows: Some(count),
        status_message: format!("{count} {label}(s) in {elapsed}ms (MongoDB OP_MSG)"),
        error: None,
    }
}

pub fn parse_mongodb_shell_or_json(query: &str, default_db: &str) -> Result<Vec<(String, BsonVal)>, String> {
    let trimmed = query.trim().trim_end_matches(';').trim();
    let lower = trimmed.to_ascii_lowercase();
    let db = if default_db.is_empty() {
        "admin".to_string()
    } else {
        default_db.to_string()
    };

    if lower == "ping" {
        return Ok(vec![
            ("ping".to_string(), BsonVal::Int32(1)),
            ("$db".to_string(), BsonVal::Str("admin".to_string())),
        ]);
    }
    if lower == "show dbs" || lower == "show databases" {
        return Ok(vec![
            ("listDatabases".to_string(), BsonVal::Int32(1)),
            ("$db".to_string(), BsonVal::Str("admin".to_string())),
        ]);
    }
    if lower == "show collections" || lower == "show tables" {
        return Ok(vec![
            ("listCollections".to_string(), BsonVal::Int32(1)),
            ("nameOnly".to_string(), BsonVal::Bool(true)),
            ("$db".to_string(), BsonVal::Str(db)),
        ]);
    }

    // Convenient `db.<collection>.<method>(...)` syntax
    if let Some(rest) = trimmed.strip_prefix("db.") {
        if let Some((coll, call)) = rest.split_once('.') {
            let coll = coll.trim();
            if let Some(args_raw) = call.strip_prefix("find(").and_then(|s| s.strip_suffix(')')) {
                let filter = if args_raw.trim().is_empty() {
                    BsonVal::Doc(Vec::new())
                } else {
                    let v: serde_json::Value = serde_json::from_str(args_raw.trim())
                        .map_err(|e| format!("Invalid JSON filter: {e}"))?;
                    BsonVal::from_json(&v)
                };
                return Ok(vec![
                    ("find".to_string(), BsonVal::Str(coll.to_string())),
                    ("filter".to_string(), filter),
                    ("limit".to_string(), BsonVal::Int32(100)),
                    ("$db".to_string(), BsonVal::Str(db)),
                ]);
            }
            if call.starts_with("count") {
                return Ok(vec![
                    ("count".to_string(), BsonVal::Str(coll.to_string())),
                    ("$db".to_string(), BsonVal::Str(db)),
                ]);
            }
            if call.starts_with("drop(") {
                return Ok(vec![
                    ("drop".to_string(), BsonVal::Str(coll.to_string())),
                    ("$db".to_string(), BsonVal::Str(db)),
                ]);
            }
            if let Some(args_raw) = call
                .strip_prefix("insertOne(")
                .and_then(|s| s.strip_suffix(')'))
            {
                let v: serde_json::Value = serde_json::from_str(args_raw.trim())
                    .map_err(|e| format!("Invalid JSON document: {e}"))?;
                return Ok(vec![
                    ("insert".to_string(), BsonVal::Str(coll.to_string())),
                    ("documents".to_string(), BsonVal::Array(vec![BsonVal::from_json(&v)])),
                    ("$db".to_string(), BsonVal::Str(db)),
                ]);
            }
            if let Some(args_raw) = call
                .strip_prefix("deleteOne(")
                .and_then(|s| s.strip_suffix(')'))
            {
                let v: serde_json::Value = serde_json::from_str(args_raw.trim())
                    .map_err(|e| format!("Invalid JSON filter: {e}"))?;
                let del_spec = BsonVal::Doc(vec![
                    ("q".to_string(), BsonVal::from_json(&v)),
                    ("limit".to_string(), BsonVal::Int32(1)),
                ]);
                return Ok(vec![
                    ("delete".to_string(), BsonVal::Str(coll.to_string())),
                    ("deletes".to_string(), BsonVal::Array(vec![del_spec])),
                    ("$db".to_string(), BsonVal::Str(db)),
                ]);
            }
        }
    }

    // Raw JSON command document, e.g. `{"find": "users", "limit": 50}`
    let val: serde_json::Value = serde_json::from_str(trimmed).map_err(|e| {
        format!(
            "MongoDB expects JSON command (e.g. {{\"find\":\"users\",\"limit\":50}}) or `show collections` / `db.users.find({{}})`: {e}"
        )
    })?;
    match BsonVal::from_json(&val) {
        BsonVal::Doc(fields) => Ok(fields),
        _ => Err("MongoDB command must be a JSON object".to_string()),
    }
}

pub fn execute_mongodb_wire(
    target: &str,
    parsed: &ParsedDbUri,
    query: &str,
    started: Instant,
) -> Result<DbQueryResult, String> {
    let cmd = parse_mongodb_shell_or_json(query, &parsed.database)?;
    let resp = run_mongodb_command(target, parsed, cmd)?;

    // Unwrap cursor.firstBatch if present
    if let Some(BsonVal::Array(batch)) = resp.doc_get("cursor").and_then(|c| c.doc_get("firstBatch"))
    {
        return Ok(mongodb_docs_to_result(batch, started, "document"));
    }
    // Unwrap listDatabases.databases
    if let Some(BsonVal::Array(dbs)) = resp.doc_get("databases") {
        return Ok(mongodb_docs_to_result(dbs, started, "database"));
    }
    // Generic single-doc command response
    let elapsed = started.elapsed().as_millis() as u64;
    if let BsonVal::Doc(fields) = resp {
        let rows: Vec<Vec<String>> = fields
            .iter()
            .map(|(k, v)| vec![k.clone(), v.to_cell_string().0])
            .collect();
        let count = rows.len();
        return Ok(DbQueryResult {
            columns: vec!["field".to_string(), "value".to_string()],
            rows,
            null_cells: Vec::new(),
            duration_ms: elapsed,
            affected_rows: Some(count),
            status_message: format!("OK ({elapsed}ms, MongoDB OP_MSG)"),
            error: None,
        });
    }
    Ok(DbQueryResult {
        duration_ms: elapsed,
        status_message: format!("OK ({elapsed}ms)"),
        ..Default::default()
    })
}

// ============================================================================
// 4. Pure-Rust ClickHouse HTTP/1.1 (`JSONCompact`) Client
// ============================================================================

fn decode_chunked_body(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let Some(crlf) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = String::from_utf8_lossy(&raw[pos..pos + crlf]);
        let size_hex = size_str.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        pos += crlf + 2;
        if chunk_len == 0 {
            break;
        }
        let end = (pos + chunk_len).min(raw.len());
        out.extend_from_slice(&raw[pos..end]);
        pos = (end + 2).min(raw.len());
    }
    out
}

pub fn execute_clickhouse_http(
    parsed: &ParsedDbUri,
    query: &str,
    started: Instant,
) -> Result<DbQueryResult, String> {
    let port = if parsed.port == 9000 {
        8123
    } else if parsed.port == 0 {
        8123
    } else {
        parsed.port
    };
    let mut stream = connect_tcp(&parsed.host, port, 4)?;
    let db = if parsed.database.is_empty() {
        "default"
    } else {
        parsed.database.as_str()
    };
    let clean_sql = query.trim().trim_end_matches(';');
    let path = format!("/?database={db}&default_format=JSONCompact");

    let mut req = format!(
        "POST {path} HTTP/1.1\r\nHost: {}:{port}\r\nConnection: close\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n",
        parsed.host,
        clean_sql.len()
    );
    if !parsed.user.is_empty() {
        req.push_str(&format!("X-ClickHouse-User: {}\r\n", parsed.user));
    }
    if !parsed.password.is_empty() {
        req.push_str(&format!("X-ClickHouse-Key: {}\r\n", parsed.password));
    }
    req.push_str("\r\n");
    req.push_str(clean_sql);

    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("ClickHouse HTTP write failed: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("ClickHouse HTTP read failed: {e}"))?;

    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("ClickHouse malformed HTTP response")?;
    let head = String::from_utf8_lossy(&raw[..sep]);
    let status_code = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(500);
    let is_chunked = head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    let body_bytes = if is_chunked {
        decode_chunked_body(&raw[sep + 4..])
    } else {
        raw[sep + 4..].to_vec()
    };
    let body = String::from_utf8_lossy(&body_bytes).trim().to_string();
    let elapsed = started.elapsed().as_millis() as u64;

    if status_code >= 400 {
        return Ok(DbQueryResult {
            duration_ms: elapsed,
            error: Some(if body.is_empty() {
                format!("ClickHouse HTTP {status_code}")
            } else {
                body
            }),
            ..Default::default()
        });
    }
    if body.is_empty() {
        return Ok(DbQueryResult {
            duration_ms: elapsed,
            status_message: format!("OK ({elapsed}ms, ClickHouse HTTP)"),
            ..Default::default()
        });
    }

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&body) {
        let columns: Vec<String> = val
            .get("meta")
            .and_then(|m| m.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| c.get("name").and_then(|n| n.as_str()).map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let mut rows = Vec::new();
        let mut null_cells = Vec::new();
        if let Some(data) = val.get("data").and_then(|d| d.as_array()) {
            for r in data {
                if let Some(cells) = r.as_array() {
                    let mut row = Vec::with_capacity(cells.len());
                    let mut nulls = Vec::with_capacity(cells.len());
                    for cell in cells {
                        match cell {
                            serde_json::Value::Null => {
                                row.push("NULL".to_string());
                                nulls.push(true);
                            }
                            serde_json::Value::String(s) => {
                                row.push(s.clone());
                                nulls.push(false);
                            }
                            other => {
                                row.push(other.to_string());
                                nulls.push(false);
                            }
                        }
                    }
                    rows.push(row);
                    null_cells.push(nulls);
                }
            }
        }
        let count = rows.len();
        return Ok(DbQueryResult {
            columns,
            rows,
            null_cells,
            duration_ms: elapsed,
            affected_rows: Some(count),
            status_message: format!("{count} row(s) returned in {elapsed}ms (ClickHouse HTTP)"),
            error: None,
        });
    }

    Ok(DbQueryResult {
        columns: vec!["result".to_string()],
        rows: vec![vec![body]],
        null_cells: vec![vec![false]],
        duration_ms: elapsed,
        affected_rows: Some(1),
        status_message: format!("OK ({elapsed}ms)"),
        error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn crypto_rfc_test_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );

        let s1 = sha1_digest(b"abc");
        let s1_hex: String = s1.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(s1_hex, "a9993e364706816aba3e25717850c26c9cd0d89d");

        let s2 = sha256_digest(b"abc");
        let s2_hex: String = s2.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            s2_hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let hm = hmac_sha256(b"key", b"The quick brown fox jumps over the lazy dog");
        let hm_hex: String = hm.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hm_hex,
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );

        // RFC 6070 / PBKDF2-HMAC-SHA256 vector: password="password", salt="salt", c=1
        let dk = pbkdf2_hmac_sha256(b"password", b"salt", 1);
        let dk_hex: String = dk.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            dk_hex,
            "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
        );

        assert_eq!(base64_encode(b"n,,"), "biws");
        assert_eq!(base64_decode("biws").unwrap(), b"n,,");
    }

    #[test]
    fn bson_roundtrip_and_op_msg_client() {
        let doc = vec![
            ("name".to_string(), BsonVal::Str("alice".to_string())),
            ("age".to_string(), BsonVal::Int32(30)),
            ("active".to_string(), BsonVal::Bool(true)),
            ("note".to_string(), BsonVal::Null),
            (
                "tags".to_string(),
                BsonVal::Array(vec![BsonVal::Str("dev".to_string())]),
            ),
        ];
        let raw = encode_bson_doc(&doc);
        let (decoded, used) = decode_bson_doc(&raw).unwrap();
        assert_eq!(used, raw.len());
        assert_eq!(decoded.doc_get("name").and_then(|v| v.as_str()), Some("alice"));
        assert_eq!(decoded.doc_get("age").and_then(|v| v.as_i64()), Some(30));
        assert_eq!(decoded.doc_get("active").and_then(|v| v.as_bool()), Some(true));
    }

    #[test]
    fn clickhouse_http_client_parses_json_compact() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let body = r#"{"meta":[{"name":"ver","type":"String"},{"name":"n","type":"Nullable(Int32)"}],"data":[["24.8.1",null]]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let parsed = ParsedDbUri {
            host: addr.ip().to_string(),
            port: addr.port(),
            user: "default".to_string(),
            password: String::new(),
            database: "default".to_string(),
        };
        let res = execute_clickhouse_http(&parsed, "SELECT version()", Instant::now()).unwrap();
        assert!(res.error.is_none());
        assert_eq!(res.columns, vec!["ver", "n"]);
        assert_eq!(res.rows, vec![vec!["24.8.1", "NULL"]]);
        assert_eq!(res.null_cells, vec![vec![false, true]]);
        let _ = srv.join();
    }

    #[test]
    fn postgres_wire_client_talks_to_mock_v3_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut len_buf = [0u8; 4];
            s.read_exact(&mut len_buf).unwrap();
            let slen = i32::from_be_bytes(len_buf) as usize;
            let mut startup = vec![0u8; slen - 4];
            s.read_exact(&mut startup).unwrap();

            // Send AuthenticationOk + ReadyForQuery
            pg_write_message(&mut s, b'R', &0i32.to_be_bytes()).unwrap();
            pg_write_message(&mut s, b'Z', b"I").unwrap();

            // Read Query ('Q')
            let (tag, _) = pg_read_message(&mut s).unwrap();
            assert_eq!(tag, b'Q');

            // Send RowDescription (2 columns: id, name)
            let mut rd = Vec::new();
            rd.extend_from_slice(&2u16.to_be_bytes());
            for name in ["id", "name"] {
                rd.extend_from_slice(name.as_bytes());
                rd.push(0);
                rd.extend_from_slice(&[0u8; 18]);
            }
            pg_write_message(&mut s, b'T', &rd).unwrap();

            // Send DataRow (1, NULL)
            let mut dr = Vec::new();
            dr.extend_from_slice(&2u16.to_be_bytes());
            dr.extend_from_slice(&1i32.to_be_bytes());
            dr.push(b'1');
            dr.extend_from_slice(&(-1i32).to_be_bytes());
            pg_write_message(&mut s, b'D', &dr).unwrap();

            pg_write_message(&mut s, b'C', b"SELECT 1\0").unwrap();
            pg_write_message(&mut s, b'Z', b"I").unwrap();
        });

        let parsed = ParsedDbUri {
            host: addr.ip().to_string(),
            port: addr.port(),
            user: "postgres".to_string(),
            password: String::new(),
            database: "postgres".to_string(),
        };
        let res = execute_postgres_wire(&parsed, "SELECT 1 AS id, NULL AS name;", Instant::now())
            .unwrap();
        assert!(res.error.is_none());
        assert_eq!(res.columns, vec!["id", "name"]);
        assert_eq!(res.rows, vec![vec!["1", "NULL"]]);
        assert_eq!(res.null_cells, vec![vec![false, true]]);
        let _ = srv.join();
    }

    #[test]
    fn mysql_wire_client_talks_to_mock_v10_server() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            // Send Initial Handshake v10
            let mut hs = Vec::new();
            hs.push(10); // protocol v10
            hs.extend_from_slice(b"8.0.36-mock\0");
            hs.extend_from_slice(&1u32.to_le_bytes());
            hs.extend_from_slice(b"12345678"); // salt part 1
            hs.push(0);
            hs.extend_from_slice(&0xf7ffu16.to_le_bytes()); // cap low
            hs.push(45); // charset
            hs.extend_from_slice(&2u16.to_le_bytes()); // status
            hs.extend_from_slice(&0x0008u16.to_le_bytes()); // cap high (CLIENT_PLUGIN_AUTH)
            hs.push(21); // auth data len
            hs.extend_from_slice(&[0u8; 10]);
            hs.extend_from_slice(b"901234567890\0"); // salt part 2
            hs.extend_from_slice(b"mysql_native_password\0");
            mysql_write_packet(&mut s, 0, &hs).unwrap();

            // Read HandshakeResponse41
            let (seq, _) = mysql_read_packet(&mut s).unwrap();
            // Send OK
            mysql_write_packet(&mut s, seq + 1, &[0x00, 0, 0, 2, 0, 0, 0]).unwrap();

            // Read COM_QUERY
            let (_, qpkt) = mysql_read_packet(&mut s).unwrap();
            assert_eq!(qpkt[0], 0x03);
            // Column count = 1
            mysql_write_packet(&mut s, 1, &[1]).unwrap();
            // Column definition: catalog, schema, table, org_table, name, org_name
            let mut col = Vec::new();
            for part in ["def", "", "", "", "ver", "ver"] {
                col.push(part.len() as u8);
                col.extend_from_slice(part.as_bytes());
            }
            col.extend_from_slice(&[0x0c, 45, 0, 0, 0, 0, 0, 0xfd, 0, 0, 0, 0, 0]);
            mysql_write_packet(&mut s, 2, &col).unwrap();
            // EOF
            mysql_write_packet(&mut s, 3, &[0xfe, 0, 0, 2, 0]).unwrap();
            // Row: "8.0.36"
            let mut row = Vec::new();
            row.push(6);
            row.extend_from_slice(b"8.0.36");
            mysql_write_packet(&mut s, 4, &row).unwrap();
            // EOF
            mysql_write_packet(&mut s, 5, &[0xfe, 0, 0, 2, 0]).unwrap();
        });

        let parsed = ParsedDbUri {
            host: addr.ip().to_string(),
            port: addr.port(),
            user: "root".to_string(),
            password: "secret".to_string(),
            database: "app".to_string(),
        };
        let res = execute_mysql_wire(&parsed, "SELECT VERSION();", Instant::now()).unwrap();
        assert!(res.error.is_none());
        assert_eq!(res.columns, vec!["ver"]);
        assert_eq!(res.rows, vec![vec!["8.0.36"]]);
        let _ = srv.join();
    }
}
