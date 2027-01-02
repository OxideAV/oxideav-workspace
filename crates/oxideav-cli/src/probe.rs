//! Container inspection and optional one-pass packet and frame statistics.

mod nals;

use super::{detect_input_format, hls_input};
use oxideav::core::{CodecParameters, Error, SharedPacket};
use oxideav::core::{Demuxer, MediaType, Result, TimeBase};
use oxideav::pipeline::{CodecPreferences, budget_from_threads};
use oxideav::{Registries, StreamDecoder};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io::Write;

#[derive(clap::Args)]
pub(super) struct Args {
    /// Local path, file:// or HTTP(S) URL. For HLS, inspect the presentation.
    input: String,
    /// Decode audio and video up to the scan limit or EOF. Report frame counts, initial
    /// output formats and changes with the frame index and PTS.
    #[arg(long)]
    decode: bool,
    /// Scan all streams for packet counts, keyframe flags and payload sizes.
    #[arg(long)]
    count_packets: bool,
    /// Stream packet times, flags and sizes in demux order. Implies
    /// --count-packets. Use --max-packets to bound a live scan.
    #[arg(long)]
    show_packets: bool,
    /// List H.264, HEVC and VVC NAL headers and SEI types and sizes
    /// within each packet. Requires --show-packets.
    #[arg(long, requires = "show_packets")]
    show_nals: bool,
    /// Only list packets flagged as keyframes. Counts and decoding still
    /// include all packets of the selected streams.
    #[arg(long, requires = "show_packets")]
    keyframes_only: bool,
    /// Report and decode only these container stream numbers. Repeat or
    /// separate with commas. The packet budget still applies to the input.
    #[arg(long, value_name = "INDEX", value_delimiter = ',')]
    select_stream: Vec<u32>,
    /// Stop after N packets across all streams. Implies --count-packets.
    /// Useful for live inputs. Decoders drain buffered output at the limit.
    #[arg(long, value_name="N", value_parser=clap::value_parser!(u64).range(1..))]
    pub(super) max_packets: Option<u64>,
    /// Set a decoder option on the given stream index. Repeat for
    /// multiple keys. See `oxideav info <codec>` for supported names.
    #[arg(long, requires = "decode", value_name = "INDEX:KEY=VALUE")]
    decoder_option: Vec<String>,
    /// Print a single JSON document.
    #[arg(long)]
    json: bool,
}

impl Args {
    pub(super) fn scans_packets(&self) -> bool {
        self.decode || self.counting()
    }

    fn selects(&self, index: u32) -> bool {
        self.select_stream.is_empty() || self.select_stream.contains(&index)
    }

    fn counting(&self) -> bool {
        self.count_packets || self.show_packets || self.max_packets.is_some()
    }

    // Keep header reporting independent of override values. Clone only
    // the parameters of streams that have an explicit option.
    fn overrides(
        &self,
        reg: &Registries,
        demuxer: &dyn Demuxer,
    ) -> Result<HashMap<u32, CodecParameters>> {
        let mut params = HashMap::new();
        for arg in &self.decoder_option {
            let syntax = || {
                Error::invalid(format!(
                    "--decoder-option {arg:?}: expected INDEX:KEY=VALUE"
                ))
            };
            let (index, kv) = arg.split_once(':').ok_or_else(syntax)?;
            let index = index.parse::<u32>().map_err(|_| syntax())?;
            if !self.selects(index) {
                return Err(Error::invalid(format!(
                    "--decoder-option: stream #{index} is outside --select-stream"
                )));
            }
            let (key, value) = kv.split_once('=').ok_or_else(syntax)?;
            let key = key.trim();
            if key.is_empty() {
                return Err(syntax());
            }
            let stream = demuxer
                .streams()
                .iter()
                .find(|s| {
                    s.index == index
                        && matches!(s.params.media_type, MediaType::Audio | MediaType::Video)
                })
                .ok_or_else(|| {
                    Error::invalid(format!(
                        "--decoder-option: no audio or video stream #{index}"
                    ))
                })?;
            let codec = &stream.params.codec_id;
            if let Some(schema) = reg.codecs.decoder_options_schema(codec)
                && !schema.is_empty()
                && !schema.iter().any(|f| f.name == key)
            {
                return Err(Error::invalid(format!(
                    "unknown {codec} decoder option {key:?} (see `oxideav info {codec}`)"
                )));
            }
            let p = params.entry(index).or_insert_with(|| stream.params.clone());
            p.options.insert(key, value.trim());
        }
        Ok(params)
    }

    pub(super) fn run(
        &self,
        reg: &Registries,
        buffer_bytes: usize,
        threads: usize,
        prefs: &CodecPreferences,
    ) -> Result<()> {
        let input = &self.input;
        let (format, file) = detect_input_format(reg, &reg.sources, input, buffer_bytes)?;
        let mut demuxer = hls_input::opening(input, || {
            reg.containers.open_demuxer(&format, file, &reg.codecs)
        })?;
        for index in &self.select_stream {
            if !demuxer.streams().iter().any(|s| s.index == *index) {
                return Err(Error::invalid(format!(
                    "--select-stream: no stream #{index}"
                )));
            }
        }
        let overrides = self.overrides(reg, &*demuxer)?;
        let header = Header::new(input, &*demuxer);
        let mut report = if self.json {
            Some(header.json(self))
        } else {
            header.print(self);
            None
        };
        // Stream the packet array before the summary, which only
        // becomes available when the scan finishes.
        let mut output = std::io::BufWriter::new(std::io::stdout());
        if self.show_packets && self.json {
            output.write_all(br#"{"packets":["#)?;
        }
        if self.scans_packets() {
            let mut first = true;
            let scan = Scan::read(
                &mut *demuxer,
                reg,
                self.decode.then_some(prefs),
                threads,
                &overrides,
                self,
                |index, pkt, demuxer| {
                    if self.show_packets && (!self.keyframes_only || pkt.is_keyframe()) {
                        let units = if self.show_nals {
                            demuxer
                                .streams()
                                .iter()
                                .find(|s| s.index == pkt.stream_index)
                                .and_then(|s| nals::Units::new(&s.params, &pkt.data))
                        } else {
                            None
                        };
                        if self.json {
                            write_json_packet(&mut output, index, pkt, first, units.as_ref())?;
                            first = false;
                        } else {
                            let mut stdout = std::io::stdout().lock();
                            write_text_packet(&mut stdout, index, pkt)?;
                            if let Some(units) = units {
                                units.print(&mut stdout)?;
                            }
                        }
                    }
                    Ok(())
                },
            )?;
            if let Some(doc) = report.as_mut() {
                scan.append(doc, self.counting());
            } else {
                scan.print(self.counting(), self.decode);
            }
        }
        if let Some(doc) = report {
            if self.show_packets {
                finish_packet_report(&mut output, &doc)?;
            } else {
                serde_json::to_writer(&mut output, &doc).map_err(std::io::Error::other)?;
            }
            writeln!(output)?;
            output.flush()?;
        }
        Ok(())
    }
}

/// Complete the JSON object after writing the individual packet records.
/// Keys and values go through the same serializer as a regular probe.
fn finish_packet_report(mut out: impl Write, doc: &Value) -> std::io::Result<()> {
    out.write_all(b"]")?;
    for (key, value) in doc.as_object().expect("header report is an object") {
        out.write_all(b",")?;
        serde_json::to_writer(&mut out, key)?;
        out.write_all(b":")?;
        serde_json::to_writer(&mut out, value)?;
    }
    out.write_all(b"}")
}

// Serialize from the stack. Building a JSON value here allocates an
// object, its keys and a nested time base for every packet.
#[derive(serde::Serialize)]
struct PacketRecord<'a> {
    corrupt: bool,
    discard: bool,
    dts: Option<i64>,
    duration: Option<i64>,
    header: bool,
    index: u64,
    keyframe: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    nal_units: Option<&'a nals::Units<'a>>,
    pts: Option<i64>,
    size_bytes: usize,
    stream_index: u32,
    time_base: PacketTimeBase,
    unit_boundary: bool,
}

#[derive(serde::Serialize)]
struct PacketTimeBase {
    den: i64,
    num: i64,
}

fn write_json_packet(
    mut out: impl Write,
    index: u64,
    pkt: &SharedPacket,
    first: bool,
    nal_units: Option<&nals::Units<'_>>,
) -> std::io::Result<()> {
    let flags = pkt.flags;
    let tb = pkt.time_base;
    if !first {
        out.write_all(b",")?;
    }
    serde_json::to_writer(
        out,
        &PacketRecord {
            corrupt: flags.corrupt,
            discard: flags.discard,
            dts: pkt.dts,
            duration: pkt.duration,
            header: flags.header,
            index,
            keyframe: flags.keyframe,
            nal_units,
            pts: pkt.pts,
            size_bytes: pkt.data.len(),
            stream_index: pkt.stream_index,
            time_base: PacketTimeBase {
                den: tb.den(),
                num: tb.num(),
            },
            unit_boundary: flags.unit_boundary,
        },
    )?;
    Ok(())
}

fn write_text_packet(mut out: impl Write, index: u64, pkt: &SharedPacket) -> std::io::Result<()> {
    let flags = pkt.flags;
    let tb = pkt.time_base;
    write!(
        out,
        "Packet #{index} stream #{} time_base={}/{}",
        pkt.stream_index,
        tb.num(),
        tb.den()
    )?;
    for (name, ticks) in [
        ("pts", pkt.pts),
        ("dts", pkt.dts),
        ("duration", pkt.duration),
    ] {
        match ticks {
            Some(t) => write!(out, " {name}={t}")?,
            None => write!(out, " {name}=?")?,
        }
    }
    write!(out, " size_bytes={}", pkt.data.len())?;
    for (label, set) in [
        ("keyframe", flags.keyframe),
        ("header", flags.header),
        ("corrupt", flags.corrupt),
        ("discard", flags.discard),
        ("unit_boundary", flags.unit_boundary),
    ] {
        if set {
            write!(out, " {label}")?;
        }
    }
    writeln!(out)
}

struct Header<'a> {
    input: &'a str,
    demuxer: &'a dyn Demuxer,
    size_bytes: Option<u64>,
    duration_us: Option<i64>,
    bit_rate: Option<u64>,
    metadata: Vec<(&'a str, &'a str)>,
}

// Some muxers repeat the same tag in multiple parts of the header.
// Retain distinct values for repeated keys, in input order.
fn distinct_tags(raw: &[(String, String)]) -> Vec<(&str, &str)> {
    let mut seen = HashSet::with_capacity(raw.len());
    raw.iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .filter(|&tag| seen.insert(tag))
        .collect()
}

impl<'a> Header<'a> {
    fn new(input: &'a str, demuxer: &'a dyn Demuxer) -> Self {
        // The size of a local playlist says nothing about its media.
        let size_bytes = if demuxer.format_name() == "hls" {
            None
        } else {
            std::fs::metadata(input)
                .ok()
                .filter(|m| m.is_file())
                .map(|m| m.len())
        };
        let duration_us = demuxer.duration_micros().or_else(|| {
            // Fall back to longest per-stream duration.
            demuxer
                .streams()
                .iter()
                .filter_map(|s| s.duration.map(|d| (s.time_base.seconds_of(d) * 1e6) as i64))
                .max()
        });

        let bit_rate = size_bytes.zip(duration_us).and_then(|(size, us)| {
            if size == 0 || us <= 0 {
                return None;
            }
            u64::try_from(u128::from(size) * 8_000_000 / (us as u128)).ok()
        });
        Self {
            input,
            demuxer,
            size_bytes,
            duration_us,
            bit_rate,
            metadata: distinct_tags(demuxer.metadata()),
        }
    }

    fn json(&self, args: &Args) -> Value {
        let streams = self
            .demuxer
            .streams()
            .iter()
            .filter(|s| args.selects(s.index))
            .map(|s| {
                let p = &s.params;
                let tb = s.time_base.as_rational();
                let mut stream = Shape::of(p).json();
                let mut fields = json!({
                    "index":s.index,
                    "codec":p.codec_id.to_string(),
                    "time_base":{"num":tb.num,"den":tb.den},
                    "duration_ticks":s.duration,
                    "start_ticks":s.start_time,
                    "bit_rate":p.bit_rate,
                    "language":p.language,
                    "frame_rate":p.frame_rate.map(|r|json!({"num":r.num,"den":r.den})),
                });
                stream
                    .as_object_mut()
                    .unwrap()
                    .append(fields.as_object_mut().unwrap());
                stream
            })
            .collect::<Vec<_>>();
        let pictures = self
            .demuxer
            .attached_pictures()
            .iter()
            .map(|p| {
                json!({
                    "mime_type":p.mime_type,
                    "picture_type":format!("{:?}", p.picture_type),
                    "description":p.description,
                    "size_bytes":p.data.len(),
                })
            })
            .collect::<Vec<_>>();
        let tags = self
            .metadata
            .iter()
            .map(|(k, v)| json!({"key":k,"value":v}))
            .collect::<Vec<_>>();
        json!({
            "input":self.input,
            "format":self.demuxer.format_name(),
            "size_bytes":self.size_bytes,
            "duration_us":self.duration_us,
            "bit_rate":self.bit_rate,
            "metadata":tags,
            "attached_pictures":pictures,
            "streams":streams,
        })
    }

    fn print(&self, args: &Args) {
        let demuxer = self.demuxer;
        let input = self.input;
        let md = &self.metadata;
        println!("Input: {input}");
        println!("Format: {}", demuxer.format_name());

        if !md.is_empty() {
            println!("Metadata:");
            let key_width = md.iter().map(|(k, _)| k.len()).max().unwrap_or(0).min(20);
            let mut prev_key: Option<&str> = None;
            for &(k, v) in md {
                // For repeated keys (e.g. sample_name:*), follow ffprobe's
                // convention of showing the key once and continuation-aligned
                // subsequent values.
                let show_key = prev_key.map(|pk| k != pk).unwrap_or(true);
                let key_cell = if show_key { k } else { "" };
                println!("    {:<kw$} : {}", key_cell, v, kw = key_width);
                prev_key = Some(k);
            }
        }

        let pictures = demuxer.attached_pictures();
        if !pictures.is_empty() {
            println!("Attached pictures:");
            for (i, pic) in pictures.iter().enumerate() {
                let mime = if pic.mime_type.is_empty() {
                    "unknown"
                } else {
                    pic.mime_type.as_str()
                };
                let size = human_bytes(pic.data.len());
                let desc = if pic.description.is_empty() {
                    String::new()
                } else {
                    format!("\"{}\"", pic.description)
                };
                println!(
                    "  #{}  {:<10}  {:<18}  {:<10}  {}",
                    i + 1,
                    mime,
                    format!("{:?}", pic.picture_type),
                    desc,
                    size
                );
            }
        }

        if let Some(us) = self.duration_us {
            let mut parts = format!("Duration: {}", format_duration_hhmmss(us));
            if let Some(bps) = self.bit_rate {
                parts += &format!(", bitrate: {} kb/s", bps / 1000);
            }
            println!("{parts}");
        } else if let Some(file_size) = self.size_bytes {
            println!("Size: {file_size} bytes");
        }

        // Stream details.
        for s in demuxer.streams().iter().filter(|s| args.selects(s.index)) {
            let p = &s.params;
            print!(
                "  Stream #{} [{:?}]  codec={}  time_base={}",
                s.index,
                p.media_type,
                p.codec_id,
                s.time_base.as_rational()
            );
            if let (Some(ch), Some(sr)) = (p.channels, p.sample_rate) {
                print!("  audio {}ch @ {} Hz", ch, sr);
                if let Some(fmt) = p.sample_format {
                    print!("  [{:?}]", fmt);
                }
                // Uncompressed PCM-style bitrate estimate when params allow.
                if let Some(fmt) = p.sample_format {
                    let bps = fmt.bytes_per_sample() * 8;
                    let est = (sr as u64) * (ch as u64) * (bps as u64);
                    if est > 0 {
                        print!("  {} kb/s", est / 1000);
                    }
                }
            }
            if let (Some(w), Some(h)) = (p.width, p.height) {
                print!("  video {}x{}", w, h);
                if let Some(pf) = p.pixel_format {
                    print!("  [{:?}]", pf);
                }
            }
            if let Some(br) = p.bit_rate {
                print!("  {} bps", br);
            }
            if let Some(d) = s.duration {
                print!("  duration={} ticks ({:.3}s)", d, s.time_base.seconds_of(d));
            }
            println!();
        }
    }
}

struct Scan {
    streams: Vec<StreamScan>,
    packets_read: u64,
    limit: Option<u64>,
    error: Option<String>,
}

struct StreamScan {
    index: u32,
    time_base: TimeBase,
    packets: u64,
    keyframes: u64,
    bytes: u64,
    decoded: Option<Decoded>,
}

#[derive(Default)]
struct Decoded {
    decoder: Option<StreamDecoder>,
    frames: u64,
    first: Option<Shape>,
    changes: Vec<(u64, Option<i64>, Shape)>,
    error: Option<String>,
}

impl Decoded {
    fn fail(&mut self, e: oxideav::core::Error) {
        self.error = Some(format!("decode error after {} frames: {e}", self.frames));
        self.decoder = None;
    }

    fn pull(&mut self) {
        let Some(dec) = self.decoder.as_mut() else {
            return;
        };
        loop {
            // StreamDecoder associates parameter events with the next
            // media frame, including events before the very first frame.
            match dec.receive_frame() {
                Ok(f) => {
                    if self.first.is_none() {
                        self.first = Some(Shape::of(dec.stream_params()));
                    } else if dec.params_changed() {
                        let shape = Shape::of(dec.stream_params());
                        let last = self.changes.last().map(|c| c.2).or(self.first);
                        if Some(shape) != last {
                            self.changes.push((self.frames, f.pts(), shape));
                        }
                    }
                    self.frames += 1;
                }
                Err(e) if e.is_need_more() || e.is_eof() => return,
                Err(e) => {
                    self.fail(e);
                    return;
                }
            }
        }
    }

    fn json(&self) -> Value {
        let changes = self
            .changes
            .iter()
            .map(|(frame, pts, shape)| {
                json!({
                    "frame":frame,"pts":pts,"shape":shape.json()
                })
            })
            .collect::<Vec<_>>();
        json!({"frames":self.frames,"first":self.first.map(Shape::json),"changes":changes,"error":self.error})
    }

    fn print(&self, s: &StreamScan) {
        print!(
            "  Stream #{}: {} frame{}",
            s.index,
            self.frames,
            if self.frames == 1 { "" } else { "s" }
        );
        if let Some(first) = self.first {
            print!(", {first}");
        }
        match self.changes.len() {
            0 => {}
            1 => print!(", 1 mid-stream shape change"),
            n => print!(", {n} mid-stream shape changes"),
        }
        if let Some(note) = &self.error {
            print!("  ({note})");
        }
        println!();
        for (frame, pts, shape) in &self.changes {
            match pts {
                Some(t) => println!(
                    "    from frame {frame} (pts {t}, {:.3}s): {shape}",
                    s.time_base.seconds_of(*t)
                ),
                None => println!("    from frame {frame}: {shape}"),
            }
        }
    }
}

impl Scan {
    fn read(
        demuxer: &mut dyn Demuxer,
        reg: &Registries,
        decode: Option<&CodecPreferences>,
        threads: usize,
        overrides: &HashMap<u32, CodecParameters>,
        args: &Args,
        mut observe: impl FnMut(u64, &SharedPacket, &dyn Demuxer) -> std::io::Result<()>,
    ) -> Result<Self> {
        let limit = args.max_packets;
        let budget = budget_from_threads(threads);
        let mut streams: Vec<_> = demuxer
            .streams()
            .iter()
            .filter(|s| args.selects(s.index))
            .map(|s| {
                let decoded = decode
                    .filter(|_| matches!(s.params.media_type, MediaType::Audio | MediaType::Video))
                    .map(|prefs| {
                        match StreamDecoder::open_with(
                            reg,
                            overrides.get(&s.index).unwrap_or(&s.params),
                            prefs,
                            &budget,
                        ) {
                            Ok(decoder) => Decoded {
                                decoder: Some(decoder),
                                ..Decoded::default()
                            },
                            Err(e) => Decoded {
                                error: Some(format!("not decoded: {e}")),
                                ..Decoded::default()
                            },
                        }
                    });
                StreamScan {
                    index: s.index,
                    time_base: s.time_base,
                    packets: 0,
                    keyframes: 0,
                    bytes: 0,
                    decoded,
                }
            })
            .collect();

        let mut packets_read = 0;
        let error = loop {
            // Do not look one packet past the limit to infer EOF. A
            // live demuxer could wait indefinitely for that next packet.
            if Some(packets_read) == limit {
                break None;
            }
            // Counting only can use the demuxer's shared packet view,
            // avoiding a copy of each compressed payload.
            let pkt = match demuxer.next_shared_packet() {
                Ok(pkt) => pkt,
                Err(e) if e.is_eof() => break None,
                Err(e) => break Some(e.to_string()),
            };
            // Keep the absolute demux index, including skipped packets.
            let index = packets_read;
            packets_read += 1;
            if !args.selects(pkt.stream_index) {
                continue;
            }
            observe(index, &pkt, demuxer)?;
            // The common case has zero-based, contiguous stream ids.
            // Retain the index lookup for sparse or reordered streams.
            let slot = pkt.stream_index as usize;
            let s = if streams
                .get(slot)
                .is_some_and(|s| s.index == pkt.stream_index)
            {
                &mut streams[slot]
            } else if let Some(s) = streams.iter_mut().find(|s| s.index == pkt.stream_index) {
                s
            } else {
                continue;
            };
            s.packets += 1;
            s.bytes += pkt.data.len() as u64;
            s.keyframes += u64::from(pkt.is_keyframe());
            if let Some(d) = &mut s.decoded
                && let Some(dec) = &mut d.decoder
            {
                match dec.send_packet(&pkt.into_packet()) {
                    Ok(()) => d.pull(),
                    Err(e) => d.fail(e),
                }
            }
        };
        for s in &mut streams {
            if let Some(d) = &mut s.decoded
                && let Some(dec) = &mut d.decoder
            {
                match dec.flush() {
                    Ok(()) => d.pull(),
                    Err(e) => d.fail(e),
                }
                d.decoder = None;
            }
        }
        Ok(Self {
            streams,
            error,
            packets_read,
            limit,
        })
    }

    fn append(&self, doc: &mut Value, count: bool) {
        doc["demux_error"] = json!(self.error);
        if let Some(limit) = self.limit {
            let reason = if self.error.is_some() {
                "demux_error"
            } else if self.packets_read == limit {
                "limit"
            } else {
                "eof"
            };
            doc["scan"] =
                json!({"max_packets":limit,"packets_read":self.packets_read,"stop_reason":reason});
        }
        for (stream, s) in doc["streams"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .zip(&self.streams)
        {
            if count {
                stream["packets"] =
                    json!({"count":s.packets,"keyframes":s.keyframes,"size_bytes":s.bytes});
            }
            if let Some(d) = &s.decoded {
                stream["decoded"] = d.json();
            }
        }
    }

    fn print(&self, count: bool, decode: bool) {
        if let Some(e) = &self.error {
            let action = if decode { "Decode" } else { "Scan" };
            println!("{action} stopped: demuxer error: {e}");
        }
        if let Some(limit) = self.limit
            && self.error.is_none()
        {
            if self.packets_read == limit {
                println!("Packet limit reached ({limit})");
            } else {
                println!(
                    "End of input after {} packets (limit {limit})",
                    self.packets_read
                );
            }
        }
        if count {
            println!("Packets:");
            for s in &self.streams {
                println!(
                    "  Stream #{}: {} packets, {} flagged keyframes, {} payload bytes",
                    s.index, s.packets, s.keyframes, s.bytes
                );
            }
        }
        if decode {
            println!("Decoded:");
            for s in &self.streams {
                if let Some(d) = &s.decoded {
                    d.print(s);
                }
            }
        }
    }
}

/// Pretty-print a byte count as `N B`, `N KB`, or `N MB`. Uses
/// kilobyte-is-1024 rounding — this is for human display only, not
/// anything that round-trips.
fn human_bytes(n: usize) -> String {
    const KB: usize = 1024;
    const MB: usize = 1024 * 1024;
    if n >= MB {
        format!("{:.1} MB", (n as f64) / (MB as f64))
    } else if n >= KB {
        format!("{} KB", n / KB)
    } else {
        format!("{} B", n)
    }
}

/// Format microseconds as `HH:MM:SS.cc` (ffprobe-compatible).
fn format_duration_hhmmss(micros: i64) -> String {
    // Round before splitting into parts so 59.999 seconds carries
    // into the next minute. unsigned_abs also covers i64::MIN.
    let cs = (micros.unsigned_abs() + 5000) / 10000;
    let sign = if micros < 0 && cs != 0 { "-" } else { "" };
    let seconds = cs / 100;
    format!(
        "{sign}{:02}:{:02}:{:02}.{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        cs % 100
    )
}

/// The output-describing fields of a stream, for change detection and
/// messages (`64x48 Yuv420P`, `44100 Hz, 2 ch, S16`).
#[derive(Clone, Copy, PartialEq, Eq)]
struct Shape {
    media: oxideav::core::MediaType,
    width: Option<u32>,
    height: Option<u32>,
    pixel_format: Option<oxideav::core::PixelFormat>,
    sample_rate: Option<u32>,
    channels: Option<u16>,
    sample_format: Option<oxideav::core::SampleFormat>,
}

impl Shape {
    fn json(self) -> Value {
        json!({
            "media_type":format!("{:?}", self.media).to_ascii_lowercase(),
            "width":self.width,
            "height":self.height,
            "pixel_format":self.pixel_format.map(|f|format!("{f:?}")),
            "sample_rate":self.sample_rate,
            "channels":self.channels,
            "sample_format":self.sample_format.map(|f|format!("{f:?}")),
        })
    }

    fn of(p: &oxideav::core::CodecParameters) -> Self {
        Self {
            media: p.media_type,
            width: p.width,
            height: p.height,
            pixel_format: p.pixel_format,
            sample_rate: p.sample_rate,
            channels: p.channels,
            sample_format: p.sample_format,
        }
    }
}

impl std::fmt::Display for Shape {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fn opt<T: std::fmt::Debug>(v: Option<T>) -> String {
            v.map_or_else(|| "?".to_owned(), |v| format!("{v:?}"))
        }
        if self.media == oxideav::core::MediaType::Audio {
            write!(
                f,
                "{} Hz, {} ch, {}",
                opt(self.sample_rate),
                opt(self.channels),
                opt(self.sample_format)
            )
        } else {
            write!(
                f,
                "{}x{} {}",
                opt(self.width),
                opt(self.height),
                opt(self.pixel_format)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centiseconds_carry_into_minutes_and_hours() {
        for (us, expected) in [
            (0, "00:00:00.00"),
            (-1, "00:00:00.00"),
            (59_994_999, "00:00:59.99"),
            (59_995_000, "00:01:00.00"),
            (3_599_999_999, "01:00:00.00"),
            (-3_600_000_000, "-01:00:00.00"),
            (i64::MIN, "-2562047788:00:54.78"),
        ] {
            assert_eq!(format_duration_hhmmss(us), expected);
        }
    }

    #[test]
    fn tags_keep_distinct_values_in_input_order() {
        let tags = [
            ("artist", "A"),
            ("title", "B"),
            ("artist", "C"),
            ("artist", "A"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()));
        assert_eq!(
            distinct_tags(&tags),
            [("artist", "A"), ("title", "B"), ("artist", "C")]
        );
    }
}

#[cfg(test)]
mod packet_output_tests {
    use super::*;
    #[test]
    fn json_stream_handles_empty_input_and_escaped_summary_fields() {
        for n in 0..=2 {
            let mut bytes = br#"{"packets":["#.to_vec();
            let mut pkt = SharedPacket::new(9, TimeBase::new(1, 90_000), vec![13, 21])
                .with_pts(-123)
                .with_duration(42);
            pkt.flags.header = true;
            pkt.flags.discard = true;
            for index in 0..n {
                write_json_packet(&mut bytes, index, &pkt, index == 0, None).unwrap();
            }
            let summary = json!({"input":"a\"b","demux_error":"line\nbreak"});
            finish_packet_report(&mut bytes, &summary).unwrap();
            let mut doc: Value = serde_json::from_slice(&bytes).unwrap();
            let packets = doc.as_object_mut().unwrap().remove("packets").unwrap();
            assert_eq!(doc, summary);
            let packets = packets.as_array().unwrap();
            assert_eq!(packets.len(), n as usize);
            for (i, pkt) in packets.iter().enumerate() {
                assert_eq!(pkt["index"], i);
                assert_eq!(pkt["stream_index"], 9);
                assert_eq!(pkt["time_base"], json!({"num":1,"den":90000}));
                assert_eq!(pkt["pts"], -123);
                assert_eq!(pkt["dts"], Value::Null);
                assert_eq!(pkt["duration"], 42);
                assert_eq!(pkt["size_bytes"], 2);
                assert_eq!(pkt["header"], true);
                assert_eq!(pkt["discard"], true);
                assert!(pkt.get("data").is_none());
            }
        }
    }
}
