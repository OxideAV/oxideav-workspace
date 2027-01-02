//! Packet-local H.26x inspection. Keep both arrays lazy so listing a
//! packet with many small units only needs scratch space for one SEI.

use oxideav::core::CodecParameters;
use oxideav_bitstream::nal::{self, NalCodec};
use serde::{Serialize, Serializer};
use std::borrow::Cow;
use std::io::{self, Write};

#[derive(Clone, Copy)]
pub(super) struct Units<'a> {
    codec: NalCodec,
    length: Option<usize>,
    data: &'a [u8],
}

impl<'a> Units<'a> {
    pub(super) fn new(params: &CodecParameters, data: &'a [u8]) -> Option<Self> {
        Self::from_config(params.codec_id.as_str(), &params.extradata, data)
    }

    fn from_config(id: &str, config: &[u8], data: &'a [u8]) -> Option<Self> {
        // A length of 0x000001xx looks like a start code. Honour
        // avcC/hvcC/vvcC instead of guessing from the packet prefix.
        let (codec, field) = match id {
            "h264" => (
                NalCodec::H264,
                config
                    .get(4)
                    .copied()
                    .filter(|_| config.first() == Some(&1)),
            ),
            "h265" | "hevc" => (
                NalCodec::Hevc,
                config
                    .get(21)
                    .copied()
                    .filter(|_| config.first() == Some(&1)),
            ),
            "h266" | "vvc" => (
                NalCodec::Vvc,
                config
                    .first()
                    .filter(|&&v| v & 0xf8 == 0xf8)
                    .map(|&v| v >> 1),
            ),
            _ => return None,
        };
        Some(Self {
            codec,
            length: field.map(|v| usize::from(v & 3) + 1),
            data,
        })
    }

    fn visit<E>(&self, mut emit: impl FnMut(Unit<'a>) -> Result<(), E>) -> Result<(), E> {
        if let Some(width) = self.length {
            let mut offset = 0;
            for result in nal::length_prefixed(self.data, width) {
                match result {
                    Ok(data) => {
                        emit(self.header(offset + width, data))?;
                        offset += width + data.len();
                    }
                    Err(e) => emit(Unit::Error {
                        offset,
                        error: e.to_string(),
                    })?,
                }
            }
        } else {
            let mut found = false;
            for unit in nal::annex_b(self.data) {
                found = true;
                emit(self.header(unit.offset, unit.data))?;
            }
            if !found && !self.data.is_empty() {
                emit(Unit::Error {
                    offset: 0,
                    error: "no Annex B start code in packet".into(),
                })?;
            }
        }
        Ok(())
    }

    fn header(&self, offset: usize, data: &'a [u8]) -> Unit<'a> {
        let Some(kind) = self.codec.nal_unit_type(data) else {
            return Unit::Error {
                offset,
                error: "truncated NAL header".into(),
            };
        };
        let sei = matches!(
            (self.codec, kind),
            (NalCodec::H264, 6) | (NalCodec::Hevc, 39 | 40) | (NalCodec::Vvc, 23 | 24)
        )
        .then(|| Messages(nal::ebsp_to_rbsp_cow(&data[self.codec.header_len()..])));
        Unit::Header {
            offset,
            size_bytes: data.len(),
            nal_unit_type: kind,
            layer_id: self.codec.layer_id(data).unwrap_or_default(),
            vcl: self.codec.is_vcl(kind),
            sei,
        }
    }

    pub(super) fn print(&self, mut out: impl Write) -> io::Result<()> {
        self.visit(|unit| {
            match unit {
                Unit::Error{offset,error} => writeln!(out,"  NAL offset={offset} error={error}")?,
                Unit::Header{offset,size_bytes,nal_unit_type,layer_id,vcl,sei} => {
                    writeln!(out,"  NAL offset={offset} size_bytes={size_bytes} nal_unit_type={nal_unit_type} layer_id={layer_id} vcl={vcl}")?;
                    if let Some(sei)=sei {
                        for message in sei.iter(){
                            match message {
                                Message::Payload{payload_type,rbsp_offset,size_bytes} => writeln!(out,"    SEI payload_type={payload_type} rbsp_offset={rbsp_offset} size_bytes={size_bytes}")?,
                                Message::Error{error} => writeln!(out,"    SEI error={error}")?,
                            }
                        }
                    }
                }
            }
            Ok(())
        })
    }
}

impl Serialize for Units<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(None)?;
        self.visit(|unit| seq.serialize_element(&unit))?;
        seq.end()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Unit<'a> {
    Header {
        offset: usize,
        size_bytes: usize,
        nal_unit_type: u8,
        layer_id: u8,
        vcl: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        sei: Option<Messages<'a>>,
    },
    Error {
        offset: usize,
        error: String,
    },
}

struct Messages<'a>(Cow<'a, [u8]>);

impl Messages<'_> {
    fn iter(&self) -> impl Iterator<Item = Message> {
        nal::sei_messages(&self.0).map(|r| match r {
            Ok(m) => Message::Payload {
                payload_type: m.payload_type,
                rbsp_offset: m.offset,
                size_bytes: m.payload.len(),
            },
            Err(e) => Message::Error {
                error: e.to_string(),
            },
        })
    }
}

impl Serialize for Messages<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum Message {
    Payload {
        payload_type: u32,
        rbsp_offset: usize,
        size_bytes: usize,
    },
    Error {
        error: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mixed_prefixes_and_escaped_sei_report_two_coordinate_systems() {
        let data = [
            0, 0, 1, 6, 5, 4, 0, 0, 3, 1, 2, 1, 1, 42, 128, 0, 0, 0, 1, 0x65, 0x80,
        ];
        let units = Units::from_config("h264", &[], &data).unwrap();
        assert_eq!(
            serde_json::to_value(units).unwrap(),
            json!([
                {"offset":3,"size_bytes":12,"nal_unit_type":6,"layer_id":0,"vcl":false,
                 "sei":[{"rbsp_offset":0,"payload_type":5,"size_bytes":4},{"rbsp_offset":6,"payload_type":1,"size_bytes":1}]},
                {"offset":19,"size_bytes":2,"nal_unit_type":5,"layer_id":0,"vcl":true}
            ])
        );
        let mut bytes = vec![];
        units.print(&mut bytes).unwrap();
        assert!(
            String::from_utf8(bytes)
                .unwrap()
                .contains("SEI payload_type=1 rbsp_offset=6 size_bytes=1")
        );
    }

    #[test]
    fn configured_prefix_takes_precedence_over_start_code_and_keeps_partial_results() {
        let mut packet = vec![0, 0, 1, 0, 0x61];
        packet.resize(260, 0x80);
        packet.extend([0, 0, 0, 3, 6]);
        let units = Units::from_config("h264", &[1, 100, 0, 34, 255], &packet).unwrap();
        let values = serde_json::to_value(units).unwrap();
        assert_eq!(values[0]["size_bytes"], 256);
        assert_eq!(values[1]["offset"], 260);
        assert!(values[1]["error"].is_string());
        assert!(Units::from_config("aac", &[], &packet).is_none());
    }

    #[test]
    fn two_byte_headers_and_broken_messages() {
        let mut hvcc = [0; 23];
        hvcc[0] = 1;
        hvcc[21] = 1;
        let units = Units::from_config("h265", &hvcc, &[0, 6, 78, 17, 5, 1, 32, 128]).unwrap();
        let one = serde_json::to_value(units).unwrap();
        assert_eq!(one[0]["layer_id"], 2);
        assert_eq!(one[0]["sei"][0]["payload_type"], 5);
        let vvc = Units::from_config("h266", &[0xf8, 0], &[4, 2, 193, 5, 3, 1, 8]).unwrap();
        let report = serde_json::to_value(vvc).unwrap();
        assert_eq!(report[0]["nal_unit_type"], 24);
        assert!(report[0]["sei"][0]["error"].is_string());
        assert!(report[1]["error"].is_string());
        let mut text = vec![];
        vvc.print(&mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("SEI error="));
        assert!(text.contains("NAL offset=6 error="));
        let missing = Units::from_config("hevc", &[], &[78, 1]).unwrap();
        assert!(serde_json::to_value(missing).unwrap()[0]["error"].is_string());
    }
}
