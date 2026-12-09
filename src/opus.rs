//! Ogg Opus file writer on libopusenc, and the `callrec encode` child process built on it.
//! The encoder runs as a child so that a codec crash cannot take the daemon down.
use anyhow::{Context, Result, bail, ensure};
use std::ffi::{CStr, CString, OsString, c_char, c_int};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub const RATE: u32 = 48000;
pub const CHANNELS: usize = 2;
/// Bytes of one interleaved f32 frame on the PCM pipe.
const FRAME_BYTES: usize = CHANNELS * size_of::<f32>();

pub const ENCODE_USAGE: &str = "usage: callrec encode BITRATE_BPS [TAG=VALUE]... FILE
  reads 48 kHz stereo f32le PCM from stdin until EOF (internal; started by `callrec run`)";

#[repr(C)]
struct OggOpusEnc {
    _opaque: [u8; 0],
}
#[repr(C)]
struct OggOpusComments {
    _opaque: [u8; 0],
}

// Declared by hand from opusenc.h and linked against the runtime library by its soname,
// so building needs libopusenc0 but not libopusenc-dev.
#[link(name = "libopusenc.so.0", kind = "dylib", modifiers = "+verbatim")]
unsafe extern "C" {
    fn ope_comments_create() -> *mut OggOpusComments;
    fn ope_comments_add(
        comments: *mut OggOpusComments,
        tag: *const c_char,
        val: *const c_char,
    ) -> c_int;
    fn ope_comments_destroy(comments: *mut OggOpusComments);
    fn ope_encoder_create_file(
        path: *const c_char,
        comments: *mut OggOpusComments,
        rate: i32,
        channels: c_int,
        family: c_int,
        error: *mut c_int,
    ) -> *mut OggOpusEnc;
    fn ope_encoder_ctl(enc: *mut OggOpusEnc, request: c_int, ...) -> c_int;
    fn ope_encoder_write_float(
        enc: *mut OggOpusEnc,
        pcm: *const f32,
        samples_per_channel: c_int,
    ) -> c_int;
    fn ope_encoder_drain(enc: *mut OggOpusEnc) -> c_int;
    fn ope_encoder_destroy(enc: *mut OggOpusEnc);
    fn ope_strerror(error: c_int) -> *const c_char;
}

// Request numbers from opus_defines.h and opusenc.h. All take or return an i32.
const OPUS_SET_BITRATE: c_int = 4002;
const OPUS_SET_COMPLEXITY: c_int = 4010;
const OPUS_SET_EXPERT_FRAME_DURATION: c_int = 4040;
const OPUS_FRAMESIZE_60_MS: i32 = 5006;
const OPE_SET_DECISION_DELAY: c_int = 14000;
const OPE_SET_MUXING_DELAY: c_int = 14002;

/// Half the encoder CPU of the default (10) with no audible loss for speech.
const COMPLEXITY: i32 = 5;
/// The library defaults hold back 2 s for decisions and 1 s per Ogg page, which is what a
/// crash or power loss would cost. These settings leave the encoded audio bit-identical and
/// cut that to the 0.2 s page plus libopusenc's 4 KiB file buffer (0.5 s at 64 kbit/s).
const DECISION_DELAY_SAMPLES: i32 = 0;
const MUXING_DELAY_SAMPLES: i32 = RATE as i32 / 5;

fn check(code: c_int, what: &str) -> Result<()> {
    if code == 0 {
        return Ok(());
    }
    // SAFETY: ope_strerror returns a static NUL-terminated string for any code.
    let msg = unsafe { CStr::from_ptr(ope_strerror(code)) }.to_string_lossy();
    bail!("{what}: {msg}")
}

fn c_string(s: &[u8], what: &str) -> Result<CString> {
    CString::new(s).with_context(|| format!("{what} contains a NUL byte"))
}

pub struct Encoder {
    enc: *mut OggOpusEnc,
}

impl Encoder {
    /// Create `path` (truncating it) and write the Opus headers with `tags` as comments.
    pub fn create(path: &Path, bitrate_bps: u32, tags: &[(&str, &str)]) -> Result<Self> {
        let c_path = c_string(path.as_os_str().as_bytes(), "file name")?;
        let bitrate = i32::try_from(bitrate_bps).context("bitrate out of range")?;
        // SAFETY: plain constructor; checked for NULL below.
        let comments = unsafe { ope_comments_create() };
        ensure!(!comments.is_null(), "libopusenc: out of memory");
        let created = (|| {
            for (tag, val) in tags {
                let (tag, val) = (
                    c_string(tag.as_bytes(), "tag")?,
                    c_string(val.as_bytes(), "tag value")?,
                );
                // SAFETY: valid comments object and NUL-terminated strings, copied by the callee.
                check(
                    unsafe { ope_comments_add(comments, tag.as_ptr(), val.as_ptr()) },
                    "adding tag",
                )?;
            }
            let mut error = 0;
            // SAFETY: valid path and comments (copied by the callee); `error` outlives the call.
            let enc = unsafe {
                ope_encoder_create_file(
                    c_path.as_ptr(),
                    comments,
                    RATE as i32,
                    CHANNELS as c_int,
                    0,
                    &mut error,
                )
            };
            if enc.is_null() {
                check(error, "creating file")?;
                bail!("creating file: libopusenc returned no encoder");
            }
            Ok(Encoder { enc })
        })();
        // SAFETY: created above, not used afterwards.
        unsafe { ope_comments_destroy(comments) };
        let encoder = created.with_context(|| format!("opening {}", path.display()))?;
        for (request, value, what) in [
            (OPUS_SET_BITRATE, bitrate, "bitrate"),
            (OPUS_SET_COMPLEXITY, COMPLEXITY, "complexity"),
            (
                OPUS_SET_EXPERT_FRAME_DURATION,
                OPUS_FRAMESIZE_60_MS,
                "frame duration",
            ),
            (
                OPE_SET_DECISION_DELAY,
                DECISION_DELAY_SAMPLES,
                "decision delay",
            ),
            (OPE_SET_MUXING_DELAY, MUXING_DELAY_SAMPLES, "muxing delay"),
        ] {
            // SAFETY: live encoder; each of these requests takes one opus_int32.
            check(
                unsafe { ope_encoder_ctl(encoder.enc, request, value) },
                what,
            )
            .context("configuring encoder")?;
        }
        Ok(encoder)
    }

    /// Encode interleaved stereo samples; a trailing half frame is a caller bug.
    pub fn write(&mut self, interleaved: &[f32]) -> Result<()> {
        assert!(interleaved.len().is_multiple_of(CHANNELS), "partial frame");
        if interleaved.is_empty() {
            return Ok(());
        }
        let frames = c_int::try_from(interleaved.len() / CHANNELS)
            .context("too many samples in one write")?;
        // SAFETY: live encoder; the slice holds `frames` * CHANNELS samples.
        check(
            unsafe { ope_encoder_write_float(self.enc, interleaved.as_ptr(), frames) },
            "encoding",
        )
    }

    /// Flush the last packets and the final Ogg page. Without this the file ends early.
    pub fn finish(self) -> Result<()> {
        // SAFETY: live encoder; Drop closes the file afterwards.
        check(unsafe { ope_encoder_drain(self.enc) }, "finalizing file")
    }

    #[cfg(test)]
    fn get(&self, request: c_int) -> i32 {
        let mut value = -1;
        // SAFETY: live encoder; these GET requests write one opus_int32.
        assert_eq!(
            unsafe { ope_encoder_ctl(self.enc, request, &mut value as *mut i32) },
            0
        );
        value
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: created by ope_encoder_create_file and destroyed exactly once.
        unsafe { ope_encoder_destroy(self.enc) };
    }
}

/// `callrec encode`: PCM on stdin to an Ogg Opus file, until EOF.
pub fn encode_stdin(args: &[OsString]) -> Result<()> {
    let [bitrate, tags @ .., path] = args else {
        bail!("{ENCODE_USAGE}")
    };
    let bitrate: u32 = bitrate
        .to_str()
        .and_then(|b| b.parse().ok())
        .with_context(|| format!("bad bitrate\n{ENCODE_USAGE}"))?;
    let tags = tags
        .iter()
        .map(|t| {
            t.to_str()
                .and_then(|t| t.split_once('='))
                .with_context(|| format!("bad tag {t:?}\n{ENCODE_USAGE}"))
        })
        .collect::<Result<Vec<_>>>()?;
    // Don't write Ogg headers until capture has supplied a complete audio frame.
    let mut enc = None;

    let mut stdin = std::io::stdin().lock();
    let mut bytes = vec![0u8; 1 << 16];
    let mut pcm: Vec<f32> = Vec::with_capacity(bytes.len() / size_of::<f32>());
    // Bytes of an incomplete frame carried over from the previous read.
    let mut have = 0;
    loop {
        match stdin.read(&mut bytes[have..]) {
            Ok(0) => break,
            Ok(n) => have += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context("reading PCM from stdin"),
        }
        let whole = have - have % FRAME_BYTES;
        if whole == 0 {
            continue;
        }
        let encoder = match &mut enc {
            Some(enc) => enc,
            None => enc.insert(Encoder::create(Path::new(path), bitrate, &tags)?),
        };
        pcm.clear();
        pcm.extend(
            bytes[..whole]
                .chunks_exact(size_of::<f32>())
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        );
        encoder.write(&pcm)?;
        bytes.copy_within(whole..have, 0);
        have -= whole;
    }
    enc.context("capture supplied no complete PCM frames")?
        .finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPE_GET_DECISION_DELAY: c_int = 14001;
    const OPE_GET_MUXING_DELAY: c_int = 14003;

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("callrec-test-{}-{name}.ogg", std::process::id()))
    }

    #[test]
    fn writes_a_tagged_ogg_opus_file_with_the_requested_delays() {
        let path = temp("tagged");
        let mut enc =
            Encoder::create(&path, 64000, &[("title", "Проба"), ("application", "demo")]).unwrap();
        // Doubles as a check of the hand-copied request numbers.
        assert_eq!(enc.get(OPE_GET_DECISION_DELAY), DECISION_DELAY_SAMPLES);
        assert_eq!(enc.get(OPE_GET_MUXING_DELAY), MUXING_DELAY_SAMPLES);
        let second: Vec<f32> = (0..RATE as usize * CHANNELS)
            .map(|i| ((i / CHANNELS) as f32 * 0.05).sin() * 0.3)
            .collect();
        enc.write(&second).unwrap();
        enc.write(&[]).unwrap();
        enc.finish().unwrap();
        let file = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let has = |needle: &[u8]| file.windows(needle.len()).any(|w| w == needle);
        assert!(file.starts_with(b"OggS") && has(b"OpusHead") && has(b"OpusTags"));
        assert!(has("title=Проба".as_bytes()) && has(b"application=demo"));
        // One second at 64 kbit/s is about 8 kB; far off means the bitrate was not applied.
        assert!(
            (4_000..16_000).contains(&file.len()),
            "{} bytes",
            file.len()
        );
    }

    #[test]
    fn unwritable_path_and_bad_arguments_are_errors() {
        assert!(Encoder::create(Path::new("/nonexistent-dir/x.ogg"), 64000, &[]).is_err());
        assert!(Encoder::create(&temp("nul\0byte"), 64000, &[]).is_err());
        let args = |a: &[&str]| a.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(encode_stdin(&args(&[])).is_err());
        assert!(encode_stdin(&args(&["fast", "x.ogg"])).is_err());
        assert!(
            encode_stdin(&args(&[
                "64000",
                "no-equals-sign",
                "/nonexistent-dir/x.ogg"
            ]))
            .is_err()
        );
    }
}
