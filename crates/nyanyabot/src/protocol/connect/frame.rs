//! 传输层分帧。
//!
//! 对应 `.agents/docs/connect-protocol.md` §2.1：
//!
//! ```text
//! +--------+------------------+
//! | u32 BE |   ciphertext     |
//! |  len   |   (len bytes)    |
//! +--------+------------------+
//! ```
//!
//! # 为什么要显式长度前缀
//!
//! WebSocket 本身有消息边界，但把「一条 WS 消息 = 一个 Noise 帧」绑死会让
//! 分片与将来的多路复用变复杂。显式长度前缀把「帧」与「载体消息」解耦：
//! 将来换 TCP / QUIC 时这一层不用改。
//!
//! # 上限
//!
//! Noise 单条消息密文上限 65535（明文 65519 + 16 tag），所以 `len` 的合法区间
//! 是 `16..=65535`（小于 16 连一个空明文的 tag 都装不下）。

use anyhow::{Result, bail};

/// 密文长度前缀占用的字节数。
pub const LEN_PREFIX: usize = 4;

/// Noise 密文的长度上限（65535）。
pub const MAX_CIPHERTEXT: usize = 65535;

/// AEAD tag 长度；密文最短也得有这个长度。
pub const MIN_CIPHERTEXT: usize = 16;

/// 一个完整帧的最大字节数（前缀 + 密文）。
pub const MAX_FRAME: usize = LEN_PREFIX + MAX_CIPHERTEXT;

/// 把密文封装成一帧。
pub fn encode_frame(ciphertext: &[u8]) -> Result<Vec<u8>> {
    if ciphertext.len() < MIN_CIPHERTEXT {
        bail!(
            "ciphertext too short: {} < {}",
            ciphertext.len(),
            MIN_CIPHERTEXT
        );
    }
    if ciphertext.len() > MAX_CIPHERTEXT {
        bail!(
            "ciphertext too large: {} > {}",
            ciphertext.len(),
            MAX_CIPHERTEXT
        );
    }
    let mut out = Vec::with_capacity(LEN_PREFIX + ciphertext.len());
    out.extend_from_slice(&(ciphertext.len() as u32).to_be_bytes());
    out.extend_from_slice(ciphertext);
    Ok(out)
}

/// 从一段字节里解出一帧，返回 `(密文, 消耗的字节数)`。
///
/// 数据不完整时返回 `Ok(None)`（**不是错误**）—— 调用方应继续读，直到够一帧。
/// 只有长度非法才返回 `Err`。
///
/// 这个区分很重要：把「还没收完」当成错误会让流式读取无法工作。
pub fn decode_frame(buf: &[u8]) -> Result<Option<(&[u8], usize)>> {
    if buf.len() < LEN_PREFIX {
        return Ok(None);
    }
    let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;

    if len < MIN_CIPHERTEXT {
        bail!("frame length {len} is below the AEAD tag size ({MIN_CIPHERTEXT})");
    }
    if len > MAX_CIPHERTEXT {
        bail!("frame length {len} exceeds the Noise message limit ({MAX_CIPHERTEXT})");
    }

    let total = LEN_PREFIX + len;
    if buf.len() < total {
        // 还没收全，等下一次读取
        return Ok(None);
    }
    Ok(Some((&buf[LEN_PREFIX..total], total)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一段长度合法的假密文。
    fn fake_ciphertext(len: usize) -> Vec<u8> {
        vec![0xAB; len]
    }

    #[test]
    fn roundtrip() {
        let ct = fake_ciphertext(64);
        let frame = encode_frame(&ct).expect("encode");
        assert_eq!(frame.len(), LEN_PREFIX + 64);

        let (decoded, consumed) = decode_frame(&frame).expect("decode").expect("complete");
        assert_eq!(decoded, ct.as_slice());
        assert_eq!(consumed, frame.len());
    }

    #[test]
    fn big_endian_length_prefix() {
        let ct = fake_ciphertext(0x0102);
        let frame = encode_frame(&ct).expect("encode");
        // 0x0102 = 258，大端应为 00 00 01 02
        assert_eq!(&frame[..4], &[0x00, 0x00, 0x01, 0x02]);
    }

    #[test]
    fn incomplete_prefix_returns_none_not_error() {
        // 少于 4 字节：还没读到长度，不是错误
        assert!(decode_frame(&[]).expect("no err").is_none());
        assert!(decode_frame(&[0x00]).expect("no err").is_none());
        assert!(decode_frame(&[0x00, 0x00, 0x01]).expect("no err").is_none());
    }

    #[test]
    fn incomplete_body_returns_none_not_error() {
        let ct = fake_ciphertext(32);
        let frame = encode_frame(&ct).expect("encode");
        // 只给一半正文
        let partial = &frame[..LEN_PREFIX + 10];
        assert!(
            decode_frame(partial).expect("no err").is_none(),
            "partial body must be treated as 'need more data', not an error"
        );
    }

    #[test]
    fn trailing_bytes_are_left_for_next_frame() {
        let ct = fake_ciphertext(32);
        let mut two = encode_frame(&ct).expect("encode");
        two.extend_from_slice(&encode_frame(&ct).expect("encode"));

        let (first, consumed) = decode_frame(&two).expect("decode").expect("complete");
        assert_eq!(first, ct.as_slice());
        assert_eq!(consumed, LEN_PREFIX + 32);

        // 剩余部分应能解出第二帧
        let (second, _) = decode_frame(&two[consumed..])
            .expect("decode2")
            .expect("complete2");
        assert_eq!(second, ct.as_slice());
    }

    #[test]
    fn too_short_ciphertext_is_refused() {
        // 短于 AEAD tag 长度：装不进一个空明文的 tag
        assert!(encode_frame(&fake_ciphertext(MIN_CIPHERTEXT - 1)).is_err());
        // 恰好等于 tag 长度是合法的（对应空明文）
        assert!(encode_frame(&fake_ciphertext(MIN_CIPHERTEXT)).is_ok());
    }

    #[test]
    fn too_long_ciphertext_is_refused() {
        assert!(encode_frame(&fake_ciphertext(MAX_CIPHERTEXT + 1)).is_err());
    }

    #[test]
    fn declared_length_out_of_range_is_an_error() {
        // 长度前缀声称 5 字节：小于 tag 大小，说明对端实现有问题或数据被破坏
        let bad = vec![0x00, 0x00, 0x00, 0x05, 1, 2, 3, 4, 5];
        assert!(decode_frame(&bad).is_err());

        // 声称 100000 字节：超过 Noise 上限
        let too_big = vec![0x00, 0x01, 0x86, 0xA0];
        assert!(decode_frame(&too_big).is_err());
    }

    #[test]
    fn max_sized_frame_roundtrips() {
        let ct = fake_ciphertext(MAX_CIPHERTEXT);
        let frame = encode_frame(&ct).expect("encode");
        assert_eq!(frame.len(), MAX_FRAME);
        let (decoded, consumed) = decode_frame(&frame).expect("decode").expect("complete");
        assert_eq!(decoded.len(), MAX_CIPHERTEXT);
        assert_eq!(consumed, MAX_FRAME);
    }
}
