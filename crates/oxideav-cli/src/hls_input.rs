//! HTTP Live Streaming as an input: what `oxideav-hls` needs told to
//! it on the side, for a program that opens its inputs through the
//! registries.
//!
//! The `hls` container is handed the bytes of a playlist and nothing
//! else. To read the presentation it also needs the playlist's URI
//! (the segments are named relative to it), something to fetch them
//! with, and the list of codecs worth fetching. [`install`] gives it
//! all three, once, after the registries are filled:
//!
//! - the `file`, `http` and `https` source drivers are replaced by
//!   ones that do the same and note what they opened
//!   (`oxideav_hls::note_opened_uri`), so the playlist's URI is known
//!   wherever the open happens — in the tool's own code or on a
//!   thread of the pipeline;
//! - over HTTP a playlist is fetched with one plain `GET`
//!   (`oxideav_http::get`), since what serves playlists, keys and
//!   signed segment URLs often answers neither `HEAD` nor `Range`, and
//!   the place a redirect led to is what the playlist's relative URIs
//!   are resolved against;
//! - variants no registered decoder takes are left out before
//!   anything of them is fetched.
//!
//! This file is shared: `oxideplay` and `oxideav-tests` include it by
//! path.

use std::sync::Arc;

use oxideav_core::{BytesSource, Result, RuntimeContext};
use oxideav_hls::{ByteRange, Fetch, HlsOptions};

/// A playlist larger than this is not one (the `hls` container's own
/// bound).
#[cfg(not(target_os = "fullrust"))]
const MAX_PLAYLIST_BYTES: u64 = 8 << 20;

/// Wire the `hls` container of `ctx` to its source drivers and codec
/// registry. Call once, after every `register`.
pub fn install(ctx: &mut RuntimeContext, options: HlsOptions) {
    ctx.sources.register_bytes("file", open_file);
    #[cfg(not(target_os = "fullrust"))]
    {
        ctx.sources.register_bytes("http", open_http);
        ctx.sources.register_bytes("https", open_http);
    }
    oxideav_hls::set_default_fetch(Some(Arc::new(|| Box::new(SegmentFetch) as Box<dyn Fetch>)));
    // With no speculative fetches there is nothing to overlap with
    // decoding. Fetch inline and avoid creating a worker per probe.
    let threaded = options.read_ahead_segments != 0;
    oxideav_hls::set_default_options(Some(
        options
            .with_decoders_of(&ctx.codecs)
            // The next segment arrives while this one is decoded.
            .with_threaded(threaded),
    ));
}

/// Run `open` — a demuxer open through the container registry — for
/// the input `uri`. Harmless around the opening of any other format.
pub fn opening<T>(uri: &str, open: impl FnOnce() -> T) -> T {
    oxideav_hls::with_playlist_uri(uri, open)
}

fn open_file(uri: &str) -> Result<Box<dyn BytesSource>> {
    let source = oxideav_source::open_file(uri)?;
    oxideav_hls::note_opened_uri(uri, uri);
    Ok(source)
}

#[cfg(not(target_os = "fullrust"))]
fn is_http(uri: &str) -> bool {
    let scheme = uri.split_once(':').map_or("", |(s, _)| s);
    scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
}

/// `true` when the path of `uri` ends in `.m3u8` or `.m3u`.
#[cfg(not(target_os = "fullrust"))]
fn named_like_a_playlist(uri: &str) -> bool {
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("m3u8") || ext.eq_ignore_ascii_case("m3u"))
}

#[cfg(not(target_os = "fullrust"))]
fn starts_a_playlist(bytes: &[u8]) -> bool {
    bytes
        .strip_prefix(b"\xEF\xBB\xBF")
        .unwrap_or(bytes)
        .starts_with(b"#EXTM3U")
}

/// One plain `GET` of a playlist, as a source.
#[cfg(not(target_os = "fullrust"))]
fn get_playlist(uri: &str) -> Result<Box<dyn BytesSource>> {
    let options = oxideav_http::GetOptions::new().with_max_bytes(MAX_PLAYLIST_BYTES);
    let got = oxideav_http::get_with(uri, None, &options)?;
    oxideav_hls::note_opened_uri(uri, &got.final_uri);
    Ok(Box::new(std::io::Cursor::new(got.body)))
}

/// The `http` / `https` driver: a seekable source over `Range`
/// requests for media files, one `GET` for a playlist.
#[cfg(not(target_os = "fullrust"))]
fn open_http(uri: &str) -> Result<Box<dyn BytesSource>> {
    if named_like_a_playlist(uri) {
        return get_playlist(uri);
    }
    match oxideav_http::HttpSource::open(uri) {
        Ok(source) => {
            oxideav_hls::note_opened_uri(uri, source.located_uri());
            Ok(Box::new(source))
        }
        // No `HEAD`, no length, no byte ranges: the mark of something
        // generated on request. If that is a playlist under another
        // name it needs none of them; anything else keeps its error.
        Err(refusal) => {
            let options = oxideav_http::GetOptions::new().with_max_bytes(MAX_PLAYLIST_BYTES);
            match oxideav_http::get_with(uri, None, &options) {
                Ok(got) if starts_a_playlist(&got.body) => {
                    oxideav_hls::note_opened_uri(uri, &got.final_uri);
                    Ok(Box::new(std::io::Cursor::new(got.body)))
                }
                _ => Err(refusal),
            }
        }
    }
}

/// Fetches what a playlist names: over HTTP with one `GET` per
/// resource (a `Range` field for a byte-range segment), anything else
/// through the drivers bundled in `oxideav-source`.
struct SegmentFetch;

impl Fetch for SegmentFetch {
    fn fetch(&mut self, uri: &str, range: Option<ByteRange>) -> Result<Vec<u8>> {
        self.fetch_located(uri, range).map(|(bytes, _)| bytes)
    }

    fn fetch_located(
        &mut self,
        uri: &str,
        range: Option<ByteRange>,
    ) -> Result<(Vec<u8>, Option<String>)> {
        #[cfg(not(target_os = "fullrust"))]
        if is_http(uri) {
            let got = oxideav_http::get(uri, range.map(|r| r.offset..r.end()))?;
            let located = (got.final_uri != uri).then_some(got.final_uri);
            return Ok((got.body, located));
        }
        let bytes = oxideav_hls::BundledFetch.fetch(uri, range)?;
        Ok((bytes, None))
    }
}

#[cfg(all(test, not(target_os = "fullrust")))]
mod tests {
    use super::*;

    #[test]
    fn playlists_are_told_by_name_and_by_content() {
        assert!(named_like_a_playlist("http://h/a/master.m3u8"));
        assert!(named_like_a_playlist("https://h/a/live.M3U8?token=a/b.ts"));
        assert!(named_like_a_playlist("http://h/list.m3u#x"));
        assert!(!named_like_a_playlist("http://h/a.m3u8/clip.mp4"));
        assert!(!named_like_a_playlist("http://h/play?file=x.m3u8"));
        assert!(!named_like_a_playlist("http://h/m3u8"));
        assert!(starts_a_playlist(b"#EXTM3U\n#EXT-X-VERSION:3\n"));
        assert!(starts_a_playlist(b"\xEF\xBB\xBF#EXTM3U\n"));
        assert!(!starts_a_playlist(b"\x00\x00\x00\x18ftyp"));
        assert!(is_http("HTTPS://h/x") && is_http("http://h/x"));
        assert!(!is_http("file:///x") && !is_http("x.m3u8") && !is_http("C:\\x"));
    }
}
