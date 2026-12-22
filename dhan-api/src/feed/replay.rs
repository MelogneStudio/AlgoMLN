use crate::feed::decoder::{decode, Packet};
use crate::feed::normalize::{
    ltp_to_paise, Deduper, LttConvention, LttDetectionResult, LttDetector, Tick,
};
use crate::feed::source::{FeedEvent, TickSource};
use serde::Deserialize;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

#[derive(Deserialize)]
struct FrameLine {
    t: f64,
    hex: String,
}

fn hex_to_bytes(hex: &str) -> Option<Vec<u8>> {
    if !hex.is_ascii() || hex.len() % 2 != 0 {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

pub struct ReplaySource {
    reader: Box<dyn BufRead + Send>,
    deduper: Deduper,
    current_time_t: Option<f64>,
    emitted_connected: bool,
    pub total_frames: usize,
    pub dropped_duplicates: usize,
    pub decode_errors: usize,
    pub ltt_detector: LttDetector,
}

impl ReplaySource {
    pub fn new(reader: Box<dyn BufRead + Send>) -> Self {
        Self {
            reader,
            deduper: Deduper::new(),
            current_time_t: None,
            emitted_connected: false,
            total_frames: 0,
            dropped_duplicates: 0,
            decode_errors: 0,
            ltt_detector: LttDetector::default(),
        }
    }

    pub fn from_file<P: AsRef<Path>>(path: P) -> std::io::Result<Self> {
        let file = File::open(path)?;
        Ok(Self::new(Box::new(BufReader::new(file))))
    }

    pub fn from_reader<R: BufRead + Send + 'static>(reader: R) -> Self {
        Self::new(Box::new(reader))
    }

    pub fn current_time_seconds(&self) -> Option<f64> {
        self.current_time_t
    }

    pub fn stale_ticks(&self) -> usize {
        self.ltt_detector.stale_count
    }

    pub fn zero_ltt_ticks(&self) -> usize {
        self.ltt_detector.no_trade_time_count
    }

    pub fn detected_convention(&self) -> Option<LttConvention> {
        self.ltt_detector
            .locked_convention
            .or(self.ltt_detector.candidate_convention)
    }
}

impl TickSource for ReplaySource {
    fn current_time_utc(&self) -> Option<i64> {
        self.current_time_t.map(|t| t as i64)
    }

    fn next(&mut self) -> Option<FeedEvent> {
        if !self.emitted_connected {
            self.emitted_connected = true;
            return Some(FeedEvent::Connected);
        }

        let mut line = String::new();
        loop {
            line.clear();
            match self.reader.read_line(&mut line) {
                Ok(0) => return None, // EOF
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }

                    let frame: FrameLine = match serde_json::from_str(trimmed) {
                        Ok(f) => f,
                        Err(_) => {
                            self.decode_errors += 1;
                            continue;
                        }
                    };

                    self.current_time_t = Some(frame.t);
                    let recv_ns = (frame.t * 1_000_000_000.0).round() as u64;

                    let bytes = match hex_to_bytes(&frame.hex) {
                        Some(b) => b,
                        None => {
                            self.decode_errors += 1;
                            continue;
                        }
                    };

                    self.total_frames += 1;
                    let (header, packet) = match decode(&bytes) {
                        Ok(res) => res,
                        Err(_) => {
                            self.decode_errors += 1;
                            continue;
                        }
                    };

                    let recv_utc = frame.t as i64;
                    match packet {
                        Packet::Ticker { ltp, ltt } => {
                            let time_utc = match self.ltt_detector.detect(ltt, recv_utc) {
                                LttDetectionResult::Valid { time_utc, .. } => time_utc,
                                LttDetectionResult::NoTradeTime | LttDetectionResult::Stale { .. } => {
                                    continue;
                                }
                            };
                            let price_paise = ltp_to_paise(ltp);
                            if !self.deduper.accept(header.security_id, time_utc, price_paise) {
                                self.dropped_duplicates += 1;
                                continue;
                            }
                            return Some(FeedEvent::Tick(Tick {
                                security_id: header.security_id,
                                price_paise,
                                time_utc,
                                volume: None,
                                recv_ns,
                            }));
                        }
                        Packet::Quote {
                            ltp,
                            ltt,
                            volume,
                            ..
                        } => {
                            let time_utc = match self.ltt_detector.detect(ltt, recv_utc) {
                                LttDetectionResult::Valid { time_utc, .. } => time_utc,
                                LttDetectionResult::NoTradeTime | LttDetectionResult::Stale { .. } => {
                                    continue;
                                }
                            };
                            let price_paise = ltp_to_paise(ltp);
                            if !self.deduper.accept(header.security_id, time_utc, price_paise) {
                                self.dropped_duplicates += 1;
                                continue;
                            }
                            return Some(FeedEvent::Tick(Tick {
                                security_id: header.security_id,
                                price_paise,
                                time_utc,
                                volume: Some(volume as i64),
                                recv_ns,
                            }));
                        }
                        Packet::Full {
                            ltp,
                            ltt,
                            volume,
                            ..
                        } => {
                            let time_utc = match self.ltt_detector.detect(ltt, recv_utc) {
                                LttDetectionResult::Valid { time_utc, .. } => time_utc,
                                LttDetectionResult::NoTradeTime | LttDetectionResult::Stale { .. } => {
                                    continue;
                                }
                            };
                            let price_paise = ltp_to_paise(ltp);
                            if !self.deduper.accept(header.security_id, time_utc, price_paise) {
                                self.dropped_duplicates += 1;
                                continue;
                            }
                            return Some(FeedEvent::Tick(Tick {
                                security_id: header.security_id,
                                price_paise,
                                time_utc,
                                volume: Some(volume as i64),
                                recv_ns,
                            }));
                        }
                        Packet::PrevClose { close, oi } => {
                            return Some(FeedEvent::PrevClose {
                                security_id: header.security_id,
                                price_paise: ltp_to_paise(close),
                                oi,
                            });
                        }
                        Packet::Disconnect { reason } => {
                            return Some(FeedEvent::Disconnected {
                                reason: Some(reason),
                            });
                        }
                        Packet::Oi { .. } | Packet::Unknown { .. } => {
                            // Ignored / passed over in tick stream
                            continue;
                        }
                    }
                }
                Err(_) => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_replay_source_mock() {
        let t1 = 1700000000.5 - 19800.0;
        let t2 = 1700000001.0 - 19800.0;
        let t3 = 1700000001.5 - 19800.0;
        let t4 = 1700000002.0 - 19800.0;
        let jsonl = format!(
            r#"{{"t": {t1}, "hex": "02100001450b00009a99a24400f15365"}}
{{"t": {t2}, "hex": "02100001450b00009a99a24400f15365"}}
{{"t": {t3}, "hex": "06100001450b00009a19a84400000000"}}
{{"t": {t4}, "hex": "02100001450b00000000aa4401f15365"}}
"#
        );
        let mut source = ReplaySource::from_reader(Cursor::new(jsonl.into_bytes()));

        // First event is Connected
        assert_eq!(source.next(), Some(FeedEvent::Connected));

        // First tick
        let ev1 = source.next().unwrap();
        match ev1 {
            FeedEvent::Tick(t) => {
                assert_eq!(t.security_id, 2885);
                assert_eq!(t.price_paise, 130080);
                assert_eq!(t.time_utc, 1700000000 - 19800);
                assert_eq!(t.recv_ns, (t1 * 1_000_000_000.0f64).round() as u64);
            }
            _ => panic!("expected tick"),
        }

        // Second tick in jsonl is identical (same time & price) -> dropped by deduper
        // Next event is PrevClose
        let ev2 = source.next().unwrap();
        match ev2 {
            FeedEvent::PrevClose {
                security_id,
                price_paise,
                ..
            } => {
                assert_eq!(security_id, 2885);
                assert_eq!(price_paise, 134480);
            }
            _ => panic!("expected PrevClose"),
        }

        // Next is third tick (new timestamp)
        let ev3 = source.next().unwrap();
        match ev3 {
            FeedEvent::Tick(t) => {
                assert_eq!(t.security_id, 2885);
                assert_eq!(t.time_utc, 1700000001 - 19800);
            }
            _ => panic!("expected tick"),
        }

        // EOF
        assert_eq!(source.next(), None);
        assert_eq!(source.dropped_duplicates, 1);
        assert_eq!(source.total_frames, 4);
    }

    #[test]
    fn hex_to_bytes_rejects_multibyte_utf8_without_panicking() {
        assert_eq!(hex_to_bytes("é"), None);
        assert_eq!(hex_to_bytes("aé"), None);
        assert_eq!(hex_to_bytes("0210"), Some(vec![0x02, 0x10]));
    }
}
