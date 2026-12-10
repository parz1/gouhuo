// SPDX-License-Identifier: MPL-2.0

//! Opus 编解码。只是把 `opus` crate 按我们的帧长和配置接上去。
//!
//! # 丢包了怎么办
//!
//! 两条路，都要用：
//!
//! - **带内 FEC**：编码器在每个包里塞上一帧的低码率副本。丢一个包时，
//!   用**下一个包**里的副本把它补回来 —— 音质比凭空猜好得多。
//!   代价是带宽涨一点，而且**要等下一个包到**，所以它只在抖动缓冲还有余量时管用。
//! - **PLC**（丢包隐藏）：解码器根据前一帧的频谱自己编一帧出来。
//!   连续丢几帧就会听出金属音，但总比静音的「咔哒」好。
//!
//! FEC 只有在编码器**知道**网络在丢包时才真的塞冗余 ——
//! `set_packet_loss_perc(0)` 等于关掉它。所以这个值要拿接收端反馈的丢包率去喂，
//! 见 [`VoiceEncoder::set_expected_loss`]。

use crate::audio::{FRAME_SAMPLES, SAMPLE_RATE};
use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};

/// 一个 Opus 包最大多少字节。
///
/// 按 [`crate::audio::FRAME_MS`] 和我们设的码率，实际包在 20–120 字节之间；
/// 留到 400 是为了给编码器在音乐/瞬态上的临时冲高留余地。
pub const MAX_PACKET: usize = 400;

/// 默认码率。
///
/// 64 kbps 用于清晰、自然的人声。48 kHz 采样本身并不能保证编码后的频带；
/// 旧 32 kbps 配置在 quality-probe 中只选到 12 kHz 的 superwideband。
/// 10 ms 帧、IPv4 的固定开销为 45.6 kbps，总计约 109.6 kbps；实际值另测。
pub const DEFAULT_BITRATE: i32 = 64_000;

/// 编码复杂度。
///
/// 保留 5：64 kbps 下提高到 8 的合成信号测量已超过单核 CPU 预算。
/// 旧 32 kbps 的性能数字不能沿用，高清配置需单独验收。
pub const DEFAULT_COMPLEXITY: i32 = 5;

pub struct VoiceEncoder {
    encoder: Encoder,
    packet: Vec<u8>,
}

impl VoiceEncoder {
    pub fn new() -> Result<Self, opus::Error> {
        Self::with_bitrate(DEFAULT_BITRATE)
    }

    /// 测量工具/高音质调用方可选择码率，其余配置与线上保持一致。
    pub fn with_bitrate(bitrate: i32) -> Result<Self, opus::Error> {
        // APM 已负责降噪/增益。编码层优先保留原声，避免 VoIP 模式再次做
        // 语音可懂度处理；Auto 让编码器按实际信号选择 SILK/Hybrid/CELT。
        let mut encoder = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Audio)?;
        encoder.set_bitrate(Bitrate::Bits(bitrate))?;
        encoder.set_complexity(DEFAULT_COMPLEXITY)?;
        encoder.set_signal(Signal::Auto)?;
        encoder.set_inband_fec(true)?;
        // 先给个典型值，接收端有反馈之后再喂真的。0 等于关掉 FEC。
        encoder.set_packet_loss_perc(10)?;
        // DTX：不说话时几乎不发包。「常驻几小时」的场景里，一屋子人大部分
        // 时间都不说话，这一条直接决定静默带宽。
        encoder.set_dtx(true)?;
        Ok(Self {
            encoder,
            packet: vec![0u8; MAX_PACKET],
        })
    }

    /// 按接收端反馈的丢包率调 FEC 的力度。
    pub fn set_expected_loss(&mut self, percent: i32) -> Result<(), opus::Error> {
        self.encoder.set_packet_loss_perc(percent.clamp(0, 100))
    }

    /// 编一帧。返回的切片借用内部缓冲，下次调用就失效。
    ///
    /// DTX 生效时 Opus 会返回一个 1–2 字节的包（或者干脆 0 字节），
    /// 调用方要自己决定发不发 —— 见 [`is_dtx`]。
    pub fn encode(&mut self, frame: &[f32]) -> Result<&[u8], opus::Error> {
        debug_assert_eq!(frame.len(), FRAME_SAMPLES);
        let n = self.encoder.encode_float(frame, &mut self.packet)?;
        Ok(&self.packet[..n])
    }
}

/// 这个包是不是 DTX 产生的「没在说话」帧。
///
/// Opus 用极短的包表示舒适噪声。判据是长度而不是内容 —— 这是 RFC 6716
/// 里定的行为，不是我们猜的。
pub fn is_dtx(packet: &[u8]) -> bool {
    packet.len() <= 2
}

/// 这个包里有没有**上一帧**的带内 FEC 副本（SILK 的 LBRR）。
///
/// libopus 在包里没有副本时，`decode_fec` 会悄悄退成 PLC 并照样返回成功，
/// 所以不能拿返回值判断「恢复了没有」。这里照 RFC 6716 读出包头的两个比特：
///
/// - TOC 的 config 0–15 才有 SILK 层（SILK-only / Hybrid）；CELT-only 没有 LBRR。
/// - 只认 code 0（一包一帧）且帧长等于 [`FRAME_SAMPLES`]：我们的编码器只产这种包；
///   其余情况保守地当作没有副本，交给 PLC。
/// - 单声道、一包一个 SILK 帧时，range coder 解出的第一个比特是 VAD 标志，
///   第二个是 LBRR 标志（RFC 6716 §4.2.3、§4.2.4）。
pub fn has_lbrr(packet: &[u8]) -> bool {
    let Some((&toc, body)) = packet.split_first() else {
        return false;
    };
    let config = toc >> 3;
    let stereo = toc & 0x04 != 0;
    let code = toc & 0x03;
    if config >= 16 || stereo || code != 0 || body.is_empty() {
        return false;
    }
    if opus::packet::get_samples_per_frame(packet, SAMPLE_RATE).ok() != Some(FRAME_SAMPLES) {
        return false;
    }
    let mut dec = RangeBits::new(body);
    let _vad = dec.bit_logp(1);
    dec.bit_logp(1)
}

/// RFC 6716 §4.1 的 range decoder，只实现读 `bit_logp` 需要的部分。
/// 常量和步骤对照 libopus 的 `entdec.c`。
struct RangeBits<'a> {
    buf: &'a [u8],
    pos: usize,
    rng: u32,
    val: u32,
    rem: u32,
}

impl<'a> RangeBits<'a> {
    const CODE_BOT: u32 = 1 << 23;
    const CODE_MASK: u32 = (1 << 31) - 1;

    fn new(buf: &'a [u8]) -> Self {
        let mut dec = Self {
            buf,
            pos: 0,
            rng: 128,
            val: 0,
            rem: 0,
        };
        dec.rem = dec.read_byte();
        dec.val = dec.rng - 1 - (dec.rem >> 1);
        dec.normalize();
        dec
    }

    fn read_byte(&mut self) -> u32 {
        let byte = self.buf.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        u32::from(byte)
    }

    fn normalize(&mut self) {
        while self.rng <= Self::CODE_BOT {
            self.rng <<= 8;
            let sym = self.rem;
            self.rem = self.read_byte();
            let sym = ((sym << 8) | self.rem) >> 1;
            self.val = ((self.val << 8) + (255 & !sym)) & Self::CODE_MASK;
        }
    }

    fn bit_logp(&mut self, logp: u32) -> bool {
        let s = self.rng >> logp;
        let bit = self.val < s;
        if bit {
            self.rng = s;
        } else {
            self.val -= s;
            self.rng -= s;
        }
        self.normalize();
        bit
    }
}

pub struct VoiceDecoder {
    decoder: Decoder,
}

impl VoiceDecoder {
    pub fn new() -> Result<Self, opus::Error> {
        Ok(Self {
            decoder: Decoder::new(SAMPLE_RATE, Channels::Mono)?,
        })
    }

    /// 解一帧。
    pub fn decode(&mut self, packet: &[u8], out: &mut [f32]) -> Result<(), opus::Error> {
        debug_assert_eq!(out.len(), FRAME_SAMPLES);
        self.decoder.decode_float(packet, out, false)?;
        Ok(())
    }

    /// 丢了一帧，让解码器自己编一帧出来（PLC）。
    ///
    /// **必须调**，不能直接塞静音：解码器有内部状态，跳过一帧会让它和真实
    /// 信号对不上，下一帧真包解出来就是错的。
    pub fn conceal(&mut self, out: &mut [f32]) -> Result<(), opus::Error> {
        debug_assert_eq!(out.len(), FRAME_SAMPLES);
        self.decoder.decode_float(&[], out, false)?;
        Ok(())
    }

    /// 用**下一个包**里带的 FEC 副本，把上一个丢掉的包补回来。
    ///
    /// 比 [`conceal`](Self::conceal) 好得多，但要求那个包真的带了冗余
    /// （发送端开了 FEC 而且当时认为在丢包）。包里没有副本时 libopus 会
    /// 悄悄做 PLC 并返回成功 —— 想知道是不是真恢复了，用 [`recover`](Self::recover)。
    ///
    /// 调完之后 `next_packet` 本身还要照常 [`decode`](Self::decode) 一次。
    pub fn decode_fec(&mut self, next_packet: &[u8], out: &mut [f32]) -> Result<(), opus::Error> {
        debug_assert_eq!(out.len(), FRAME_SAMPLES);
        self.decoder.decode_float(next_packet, out, true)?;
        Ok(())
    }

    /// 丢了一帧、下一个包已经在手里：包里有 FEC 副本就用它恢复并返回 `true`；
    /// 没有副本返回 `false`，**不动解码器状态**，调用方接着做 PLC。
    pub fn recover(&mut self, next_packet: &[u8], out: &mut [f32]) -> bool {
        has_lbrr(next_packet) && self.decode_fec(next_packet, out).is_ok()
    }
}

/// 编码器产生的前置延迟（采样点）。
///
/// 算端到端延迟时**必须加上它** —— M1 第一版漏了，导致报出来的数字偏小。
/// 它是编码器内部前瞻窗口的长度，跟帧长无关。
pub fn encoder_lookahead(encoder: &mut VoiceEncoder) -> u32 {
    encoder.encoder.get_lookahead().unwrap_or(0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 检查实际包和解码信号：48 kHz 的输入不能悄悄变成电话频带。
    #[test]
    fn default_preserves_high_frequency_audio() {
        let (fullband_frames, high_band) = high_frequency_level(VoiceEncoder::new().unwrap());
        let mut old = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::Voip).unwrap();
        old.set_bitrate(Bitrate::Bits(32_000)).unwrap();
        old.set_complexity(5).unwrap();
        old.set_signal(Signal::Voice).unwrap();
        old.set_inband_fec(true).unwrap();
        old.set_packet_loss_perc(10).unwrap();
        old.set_dtx(true).unwrap();
        let (_, old_high_band) = high_frequency_level(VoiceEncoder {
            encoder: old,
            packet: vec![0; MAX_PACKET],
        });
        assert!(fullband_frames >= 90, "fullband frames: {fullband_frames}");
        // 至少保留输入高频幅度的 20%，并明显优于旧线上配置。
        // 这是频带回归判据，不能当作真人音质评分。
        assert!(
            high_band > 0.02 && high_band > old_high_band * 1.5,
            "12 kHz amplitude: new={high_band}, old={old_high_band}"
        );
    }

    fn high_frequency_level(mut enc: VoiceEncoder) -> (usize, f32) {
        let mut dec = VoiceDecoder::new().unwrap();
        let mut out = vec![0.0; FRAME_SAMPLES];
        let mut high_band_energy = 0.0;
        let mut fullband_frames = 0;
        for k in 0..100 {
            let frame: Vec<f32> = (0..FRAME_SAMPLES)
                .map(|i| {
                    let t = (k * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                    0.15 * (std::f32::consts::TAU * 440.0 * t).sin()
                        + 0.1 * (std::f32::consts::TAU * 12_000.0 * t).sin()
                })
                .collect();
            let packet = enc.encode(&frame).unwrap();
            if opus::packet::get_bandwidth(packet).unwrap() == opus::Bandwidth::Fullband {
                fullband_frames += 1;
            }
            dec.decode(packet, &mut out).unwrap();
            if k >= 20 {
                // 12 kHz 的正交投影，避开编码器启动阶段；不要求相位一致。
                let (mut re, mut im) = (0.0, 0.0);
                for (i, sample) in out.iter().enumerate() {
                    let phase = std::f32::consts::TAU * 12_000.0 * i as f32 / SAMPLE_RATE as f32;
                    re += sample * phase.cos();
                    im += sample * phase.sin();
                }
                high_band_energy += (re * re + im * im).sqrt() * 2.0 / FRAME_SAMPLES as f32;
            }
        }
        (fullband_frames, high_band_energy / 80.0)
    }

    fn tone(samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE as f32;
                0.3 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
            })
            .collect()
    }

    #[test]
    fn a_frame_round_trips() {
        let mut enc = VoiceEncoder::new().unwrap();
        let mut dec = VoiceDecoder::new().unwrap();
        let input = tone(FRAME_SAMPLES);

        let packet = enc.encode(&input).unwrap().to_vec();
        assert!(!packet.is_empty());
        assert!(packet.len() <= MAX_PACKET);

        let mut out = vec![0.0; FRAME_SAMPLES];
        dec.decode(&packet, &mut out).unwrap();
        // Opus 是有损的，不比对样点；只要求它确实出了声音而不是静音。
        let energy: f32 = out.iter().map(|s| s * s).sum();
        assert!(energy > 0.0, "解出来是静音");
    }

    /// 一整段语音过一遍编解码，能量不该差一个数量级。
    #[test]
    fn a_tone_survives_the_codec() {
        let mut enc = VoiceEncoder::new().unwrap();
        let mut dec = VoiceDecoder::new().unwrap();
        let frames = 50;
        let input = tone(FRAME_SAMPLES * frames);

        let mut output = Vec::with_capacity(input.len());
        let mut out = vec![0.0; FRAME_SAMPLES];
        for chunk in input.chunks(FRAME_SAMPLES) {
            let packet = enc.encode(chunk).unwrap().to_vec();
            dec.decode(&packet, &mut out).unwrap();
            output.extend_from_slice(&out);
        }

        // 跳过开头：编码器有前瞻，前几帧是在爬坡
        let skip = FRAME_SAMPLES * 10;
        let energy_in: f32 = input[skip..].iter().map(|s| s * s).sum();
        let energy_out: f32 = output[skip..].iter().map(|s| s * s).sum();
        let ratio = energy_out / energy_in;
        assert!(
            (0.5..2.0).contains(&ratio),
            "能量差太多：进去 {energy_in:.1}，出来 {energy_out:.1}"
        );
    }

    /// PLC 必须出点东西，而且**必须调**，不能跳过。
    #[test]
    fn concealment_produces_a_frame() {
        let mut enc = VoiceEncoder::new().unwrap();
        let mut dec = VoiceDecoder::new().unwrap();
        let input = tone(FRAME_SAMPLES * 5);
        let mut out = vec![0.0; FRAME_SAMPLES];

        // 先喂几帧让解码器有状态
        for chunk in input.chunks(FRAME_SAMPLES).take(4) {
            let packet = enc.encode(chunk).unwrap().to_vec();
            dec.decode(&packet, &mut out).unwrap();
        }

        let mut concealed = vec![0.0; FRAME_SAMPLES];
        dec.conceal(&mut concealed).unwrap();
        let energy: f32 = concealed.iter().map(|s| s * s).sum();
        assert!(energy > 0.0, "PLC 出的是纯静音 —— 那还不如不做");
    }

    /// 静音时 DTX 应该把包压到几乎没有。「常驻几小时」靠的就是这一条。
    #[test]
    fn dtx_shrinks_silence_to_almost_nothing() {
        let mut enc = VoiceEncoder::new().unwrap();
        let silence = vec![0.0f32; FRAME_SAMPLES];

        // 前几帧编码器还在判断，跑够久再看
        let mut sizes = Vec::new();
        for _ in 0..100 {
            sizes.push(enc.encode(&silence).unwrap().len());
        }
        let tail = &sizes[50..];
        let dtx_frames = tail.iter().filter(|&&n| is_dtx(&vec![0u8; n])).count();
        assert!(
            dtx_frames > tail.len() / 2,
            "静音时大部分帧该是 DTX，实际只有 {dtx_frames}/{}：{:?}",
            tail.len(),
            &tail[..10]
        );
    }

    /// 前瞻延迟必须报得出来 —— 算端到端时要加上它，M1 漏过一次。
    #[test]
    fn lookahead_is_reported() {
        let mut enc = VoiceEncoder::new().unwrap();
        let lookahead = encoder_lookahead(&mut enc);
        assert!(lookahead > 0, "前瞻是 0，多半是取值失败了");
        let ms = lookahead as f64 * 1000.0 / SAMPLE_RATE as f64;
        assert!((0.5..10.0).contains(&ms), "前瞻 {ms:.2} ms，不像真的");
    }

    /// 合成的「浊音」：基频在 110–170 Hz 之间摆、带两个共振峰、音节式包络。
    /// 纯正弦会被编码器当音乐，走不到 SILK 层，测不到 LBRR。
    fn voiced(k: usize) -> Vec<f32> {
        use std::f32::consts::TAU;
        (0..FRAME_SAMPLES)
            .map(|i| {
                let t = (k * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
                let f0 = 140.0 + 30.0 * (TAU * 3.0 * t).sin();
                let envelope = 0.5 + 0.5 * (TAU * 4.0 * t).sin().abs();
                let formant =
                    |f: f32, center: f32, width: f32| (-((f - center) / width).powi(2)).exp();
                let sample: f32 = (1..30)
                    .map(|h| {
                        let f = h as f32 * f0;
                        let gain = 1.0 + 2.0 * formant(f, 700.0, 300.0) + formant(f, 1200.0, 400.0);
                        gain / h as f32 * (TAU * f * t).sin()
                    })
                    .sum();
                0.08 * envelope * sample
            })
            .collect()
    }

    fn voiced_packets(enc: &mut VoiceEncoder, frames: usize) -> Vec<Vec<u8>> {
        (0..frames)
            .map(|k| enc.encode(&voiced(k)).unwrap().to_vec())
            .collect()
    }

    /// 线上配置（Audio、64 kbps、预期丢包 10%）在人声上确实带 LBRR。
    /// 2026-12 实测：全是 Hybrid 包。哪天编码配置一改变成 CELT-only，FEC 解码就
    /// 什么也恢复不了 —— 这条测试会先红。
    #[test]
    fn production_voice_packets_carry_fec() {
        let packets = voiced_packets(&mut VoiceEncoder::new().unwrap(), 200);
        assert!(!has_lbrr(&packets[0]), "第一包前面没有帧，不该有副本");
        let with = packets[20..].iter().filter(|p| has_lbrr(p)).count();
        assert!(
            with * 10 >= (packets.len() - 20) * 9,
            "只有 {with}/{} 个人声包带 FEC 副本",
            packets.len() - 20
        );
    }

    /// `has_lbrr` 必须和 libopus 的实际行为一致：说有副本时 FEC 解码的结果和 PLC 不同，
    /// 说没有时两者逐样点相同（libopus 退成了 PLC）。两种包都要覆盖到：
    /// 编码器起步阶段、预期丢包为 0 时都不带副本。
    #[test]
    fn has_lbrr_agrees_with_libopus() {
        let mut enc = VoiceEncoder::new().unwrap();
        let mut packets = voiced_packets(&mut enc, 60);
        enc.set_expected_loss(0).unwrap();
        packets.extend((60..120).map(|k| enc.encode(&voiced(k)).unwrap().to_vec()));

        let (mut with, mut without) = (0, 0);
        let mut fec = vec![0.0; FRAME_SAMPLES];
        let mut plc = vec![0.0; FRAME_SAMPLES];
        for lost in (1..packets.len() - 1).step_by(3) {
            let mut a = VoiceDecoder::new().unwrap();
            let mut b = VoiceDecoder::new().unwrap();
            for p in &packets[..lost] {
                a.decode(p, &mut fec).unwrap();
                b.decode(p, &mut plc).unwrap();
            }
            let next = &packets[lost + 1];
            a.decode_fec(next, &mut fec).unwrap();
            b.conceal(&mut plc).unwrap();
            let differs = fec != plc;
            assert_eq!(
                has_lbrr(next),
                differs,
                "第 {} 包判断和 libopus 不一致",
                lost + 1
            );
            if differs {
                with += 1;
            } else {
                without += 1;
            }
        }
        assert!(
            with > 5 && without > 5,
            "两种包都要测到：有 {with}，无 {without}"
        );
    }

    /// 丢一帧时，用下一包的副本恢复要比 PLC 明显接近原本解出来的声音。
    /// 2026-12 在这个信号上：FEC 约 +6 dB，PLC 约 −2.5 dB（相对未丢包的解码结果）。
    #[test]
    fn fec_recovery_beats_concealment() {
        let packets = voiced_packets(&mut VoiceEncoder::new().unwrap(), 300);
        let mut reference = Vec::new();
        let mut dec = VoiceDecoder::new().unwrap();
        let mut out = vec![0.0; FRAME_SAMPLES];
        for p in &packets {
            dec.decode(p, &mut out).unwrap();
            reference.push(out.clone());
        }
        let mut snr = |use_fec: bool| {
            let mut dec = VoiceDecoder::new().unwrap();
            let (mut signal, mut error) = (0.0f64, 0.0f64);
            for (k, p) in packets.iter().enumerate() {
                if k >= 100 && k % 10 == 0 {
                    if !(use_fec && dec.recover(&packets[k + 1], &mut out)) {
                        dec.conceal(&mut out).unwrap();
                    }
                    for (a, b) in out.iter().zip(&reference[k]) {
                        signal += f64::from(b * b);
                        error += f64::from((a - b) * (a - b));
                    }
                } else {
                    dec.decode(p, &mut out).unwrap();
                }
            }
            10.0 * (signal / error).log10()
        };
        let (fec, plc) = (snr(true), snr(false));
        assert!(fec > plc + 3.0, "FEC {fec:.1} dB，PLC {plc:.1} dB");
    }

    #[test]
    fn has_lbrr_rejects_what_it_cannot_vouch_for() {
        assert!(!has_lbrr(&[]));
        assert!(!has_lbrr(&[0x08]));
        // CELT-only 包没有 SILK 层。
        let mut celt = Encoder::new(SAMPLE_RATE, Channels::Mono, Application::LowDelay).unwrap();
        celt.set_inband_fec(true).unwrap();
        celt.set_packet_loss_perc(30).unwrap();
        let mut celt = VoiceEncoder {
            encoder: celt,
            packet: vec![0; MAX_PACKET],
        };
        for p in voiced_packets(&mut celt, 50) {
            assert!(p[0] >> 3 >= 16);
            assert!(!has_lbrr(&p));
        }
        // 帧长对不上（20 ms 的 SILK 包）也不认，交给 PLC。
        let mut packet = voiced_packets(&mut VoiceEncoder::new().unwrap(), 30)
            .pop()
            .unwrap();
        packet[0] = (packet[0] & 0x07) | (1 << 3); // config 1：SILK NB 20 ms
        assert!(!has_lbrr(&packet));
    }

    #[test]
    fn expected_loss_is_clamped() {
        let mut enc = VoiceEncoder::new().unwrap();
        // 接收端反馈的数字不一定干净，不能因此让编码器报错
        enc.set_expected_loss(-5).unwrap();
        enc.set_expected_loss(500).unwrap();
        enc.set_expected_loss(10).unwrap();
    }
}
