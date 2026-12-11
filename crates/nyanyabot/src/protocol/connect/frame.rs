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

#[cfg(test)]
mod tests_extra {
    use super::*;

    /// anyhow 的 `bail!` 没有错误变体可 `matches!`，因此这里用**整条文案逐字节相等**
    /// 作为等价（且更强）的钉法：既锁住分支走对了，也锁住诊断里带上了可修的数值。
    fn err_text<T: std::fmt::Debug>(result: Result<T>) -> String {
        result.expect_err("expected an error").to_string()
    }

    /// 编解码两端的合法区间必须**共用同一组常量**，且拒绝时把「实际值 / 界限值」都
    /// 打出来。失败模式：诊断只说 "too short" 不说多长，运维对着 Noise 规范数字
    /// 猜半天；以及 `MIN`/`MAX` 被单边改动后，一端能编、另一端解不出来，
    /// 表现为「本机自测全绿、连上真机就断连」。
    #[test]
    fn the_encoding_boundaries_are_the_same_numbers_the_decoder_checks() {
        // 下界：16 是「空明文的 tag」，合法；15 必须被拒
        let too_short = vec![0xAB; MIN_CIPHERTEXT - 1];
        assert_eq!(
            err_text(encode_frame(&too_short)),
            format!(
                "ciphertext too short: {} < {MIN_CIPHERTEXT}",
                MIN_CIPHERTEXT - 1
            ),
        );
        // 上界：65535 合法；65536 必须被拒，且报的是真实长度而不是回绕后的 0
        let too_long = vec![0xAB; MAX_CIPHERTEXT + 1];
        assert_eq!(
            err_text(encode_frame(&too_long)),
            format!(
                "ciphertext too large: {} > {MAX_CIPHERTEXT}",
                MAX_CIPHERTEXT + 1
            ),
        );
        assert_eq!(
            err_text(encode_frame(&[])),
            "ciphertext too short: 0 < 16",
            "空切片是最常见的调用方失误，诊断必须说清是「太短」而不是「太大」"
        );
    }

    /// 长度前缀写的是**密文长度**，不是整帧长度。若有人写成 `out.len() as u32`，
    /// 解出来会多算 4 字节，于是每一帧都「永远差 4 字节没收齐」——
    /// `decode_frame` 一路返回 `Ok(None)`，握手第一条消息就卡死，且没有任何错误。
    /// 这里用最小的合法帧（16 字节密文）钉住前缀值：`00 00 00 10`。
    #[test]
    fn the_prefix_carries_the_ciphertext_length_not_the_frame_length() {
        let ct = vec![0xAB; MIN_CIPHERTEXT];
        let frame = encode_frame(&ct).expect("encode");
        assert_eq!(&frame[..LEN_PREFIX], &[0x00, 0x00, 0x00, 0x10]);
        assert_eq!(frame.len(), LEN_PREFIX + MIN_CIPHERTEXT);
        let (ct, consumed) = decode_frame(&frame).expect("no err").expect("complete");
        assert_eq!(consumed, frame.len(), "consumed 必须吃掉整帧，不留半个前缀");
        assert_eq!(ct.len(), MIN_CIPHERTEXT, "解出的密文不得把前缀算进去");
    }

    /// `len == 0` 是「对端刚把缓冲区清零就发出来了」的形状。它**必须报错**，
    /// 不能被当成一个合法的空帧返回。若改成返回 `Ok(Some((&[][..], 4)))`，
    /// 调用方每次 keepalive 都会向前推进 4 个不属于帧的字节，整条流的帧边界
    /// 从此永久错位，症状是之后每一条消息 AEAD tag 校验都失败、连接反复重连。
    #[test]
    fn a_zero_length_prefix_is_refused_as_undersized_not_as_an_empty_frame() {
        let err = err_text(decode_frame(&[0x00, 0x00, 0x00, 0x00]));
        assert_eq!(err, "frame length 0 is below the AEAD tag size (16)");
        // 后面带了正文也不得改变判定：非法长度与「收没收齐」无关
        assert_eq!(
            err_text(decode_frame(&[0x00, 0x00, 0x00, 0x00, 1, 2, 3])),
            "frame length 0 is below the AEAD tag size (16)"
        );
    }

    /// 顺序即契约：**先判长度合法性，再判收没收齐**。所以一个越界长度即使只发了
    /// 4 个字节也必须是 `Err`，不能因为「正文还没到」而退化成 `Ok(None)`。
    /// 反过来的话，一个坏对端（或一段被截断的流）会让本地一直等待，
    /// 把「协议违规」这个确定的错演化成「对端无响应」这种查不出根因的挂起。
    #[test]
    fn an_out_of_range_length_fails_even_when_no_body_has_arrived() {
        // 只发前缀、0 字节正文：仍然必须是错误，而不是 None
        assert_eq!(
            err_text(decode_frame(&[0x00, 0x00, 0x00, 0x0F])),
            "frame length 15 is below the AEAD tag size (16)"
        );
        assert_eq!(
            err_text(decode_frame(&[0x00, 0x01, 0x00, 0x00])),
            "frame length 65536 exceeds the Noise message limit (65535)"
        );
        // 对照：同一长度**在范围内**时，缺正文必须是 None（否则流式读取直接废掉）
        assert!(
            decode_frame(&[0x00, 0x00, 0x00, 0x10, 0xAB])
                .expect("no err")
                .is_none(),
            "合法长度 + 正文未收齐 = 继续读，不是错误"
        );
    }

    /// 长度按 `u32` 读、按 `usize` 用。若中间过了一道 `as i32`，`0xFFFFFFFF`
    /// 会变成 `-1`，于是报出「小于 tag 大小」这种**指错方向**的诊断；
    /// 更糟的是某些平台上 `-1 as usize` 又变回极大值。这条把报文里的数字钉成
    /// 4294967295，任何一次数值回绕都会红。
    #[test]
    fn a_saturated_length_is_reported_verbatim_without_sign_or_truncation() {
        assert_eq!(
            err_text(decode_frame(&[0xFF, 0xFF, 0xFF, 0xFF])),
            "frame length 4294967295 exceeds the Noise message limit (65535)"
        );
        // 恰好越界一格 vs 恰好合法：合法区间是闭区间 16..=65535。
        // 两个合法端点在「只有前缀」时都必须安静地返回 None（不是 Err）。
        for legal in [MIN_CIPHERTEXT as u32, MAX_CIPHERTEXT as u32] {
            assert!(
                matches!(decode_frame(&legal.to_be_bytes()), Ok(None)),
                "长度 {legal} 合法，正文未到只表示未收齐，报错会让流式读取无法工作"
            );
        }
    }

    /// 完整性判定用的是严格小于：`total - 1` 字节 → `None`，`total` 字节 → `Some`。
    /// 若写成 `<=`，每条**恰好**填满一次读取的帧都要多等 1 字节才会被交付，
    /// 表现为「最后一条消息偶发不到、必须下一条消息来了才被带出来」——
    /// 只在帧边界正好对齐读取边界时出现，几乎不可复现。
    #[test]
    fn the_last_byte_of_the_body_is_what_makes_a_frame_complete() {
        let body = vec![0xCD; 20];
        let frame = encode_frame(&body).expect("encode");
        let total = LEN_PREFIX + 20;
        assert_eq!(frame.len(), total);
        assert!(
            decode_frame(&frame[..total - 1]).expect("no err").is_none(),
            "少 1 字节仍是未收齐"
        );
        let (ct, consumed) = decode_frame(&frame).expect("no err").expect("complete");
        assert_eq!(consumed, total, "刚好 total 字节时必须判定为完整，不能再等");
        assert_eq!(ct, &[0xCDu8; 20][..]);
    }

    /// 密文**内容**里出现像长度前缀的字节序列时不得被二次解析。
    /// 这一条防的是「把扫描当解析」的实现（比如按 `00 00` 找帧头）：
    /// Noise 密文是高熵随机字节，出现这种前缀的概率不低，一旦实现改成内容嗅探，
    /// 就会在密文中间切一刀，症状是随机的大帧损坏而小帧永远正常。
    #[test]
    fn a_ciphertext_that_looks_like_a_length_prefix_is_carried_verbatim() {
        let mut ct = vec![0x00u8, 0x00, 0x00, 0x05]; // 看起来像「下一帧长 5」
        ct.extend_from_slice(&[0xEE; 20]);
        let frame = encode_frame(&ct).expect("encode");
        let (decoded, consumed) = decode_frame(&frame).expect("no err").expect("complete");
        assert_eq!(
            decoded,
            ct.as_slice(),
            "前缀之后的字节必须原样交付，不得再解释"
        );
        assert_eq!(consumed, frame.len(), "整帧只有一帧，内部不得被切分");
    }

    /// 逐字节喂进去，**任何一步都不许报错**，直到最后一字节才完整。
    /// 这就是 WebSocket 分片 / 慢网络下的真实形状。若实现把「读到的字节数不足」
    /// 当成错误抛给上层，链路层就会在第一次分片时拆掉连接，
    /// 症状是「网络稍差就连不上，同机房测试一切正常」。
    #[test]
    fn a_frame_dribbled_in_one_byte_at_a_time_is_never_an_error() {
        let ct: Vec<u8> = (0..17u8).collect();
        let frame = encode_frame(ct.as_slice()).expect("encode");
        for seen in 0..frame.len() - 1 {
            let outcome = decode_frame(&frame[..seen])
                .unwrap_or_else(|err| panic!("{seen} 字节时就报错：{err}"));
            assert!(outcome.is_none(), "{seen} 字节时不该判定为完整帧");
        }
        let (decoded, consumed) = decode_frame(&frame)
            .expect("no err at full length")
            .expect("complete at full length");
        assert_eq!(decoded, ct.as_slice());
        assert_eq!(consumed, frame.len());
    }

    /// 一次读取里塞进多帧时必须能靠 `consumed` 逐帧走完，一帧不丢、一帧不重。
    /// 这是 `link` 侧缓冲区的实际用法：若上层只取第一帧而丢掉 `consumed` 之后的
    /// 尾巴，用户看到的是「高峰期偶发丢消息、空闲时一切正常」，
    /// 因为一次读进多帧本身就是高吞吐才有的现象。
    #[test]
    fn several_frames_delivered_in_one_read_are_all_walked() {
        let sizes = [MIN_CIPHERTEXT, 40, 1_000];
        let mut buf = Vec::new();
        for size in sizes {
            let body = vec![0xA5; size];
            buf.extend_from_slice(&encode_frame(&body).expect("encode"));
        }
        let mut cursor = 0usize;
        let mut seen = Vec::new();
        while let Some((ct, consumed)) = decode_frame(&buf[cursor..]).expect("no err") {
            seen.push(ct.len());
            assert!(
                ct.iter().all(|b| *b == 0xA5),
                "帧内容必须完整落在本帧内，说明帧边界没切歪"
            );
            cursor += consumed;
        }
        assert_eq!(seen, sizes.to_vec(), "三帧都要被走完，长度一字不差");
        assert_eq!(
            cursor,
            buf.len(),
            "consumed 累加必须正好吃掉整个缓冲区，不留尾巴"
        );
    }
}
