use std::io::{self, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};

use thiserror::Error;

pub struct Muxer {
    audio_only: bool,
    child: Child,
    stderr: std::thread::JoinHandle<io::Result<Vec<u8>>>,
    video_pts: u64,
    audio_pts: u64,
}

#[derive(Error, Debug)]
pub enum MuxerInitError {
    #[error("could not spawn ffmpeg")]
    FfmpegSpawn(io::Error),
    #[error(transparent)]
    Other(#[from] io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    I420,
    /// RGB24, vertically flipped (basically, output from glReadPixels).
    Rgb24Flipped,
}

impl PixelFormat {
    fn fourcc(self) -> &'static [u8; 4] {
        match self {
            PixelFormat::I420 => b"I420",
            PixelFormat::Rgb24Flipped => b"24BG",
        }
    }
}

fn v<W: Write>(mut writer: W, mut value: u64) -> Result<(), io::Error> {
    let mut elements = [0; 10];
    let mut i = 10;

    loop {
        i -= 1;

        elements[i] = value as u8 & 127;
        if i < 9 {
            elements[i] |= 128;
        }

        value /= 128;
        if value == 0 {
            break;
        }
    }

    writer.write_all(&elements[i..])?;

    Ok(())
}

fn vb<W: Write>(mut writer: W, data: &[u8]) -> Result<(), io::Error> {
    v(&mut writer, data.len() as u64)?;
    writer.write_all(data)?;

    Ok(())
}

fn crc32(data: &[u8]) -> u32 {
    #[rustfmt::skip]
    const TABLE: [u32; 16] = [
        0x00000000, 0x04C11DB7, 0x09823B6E, 0x0D4326D9,
        0x130476DC, 0x17C56B6B, 0x1A864DB2, 0x1E475005,
        0x2608EDB8, 0x22C9F00F, 0x2F8AD6D6, 0x2B4BCB61,
        0x350C9B64, 0x31CD86D3, 0x3C8EA00A, 0x384FBDBD,
    ];

    let mut crc = 0;
    for &byte in data {
        crc ^= (byte as u32) << 24;
        crc = (crc << 4) ^ TABLE[(crc >> 28) as usize];
        crc = (crc << 4) ^ TABLE[(crc >> 28) as usize];
    }
    crc
}

fn packet<W: Write>(mut writer: W, startcode: u64, data: &[u8]) -> Result<(), io::Error> {
    let packet_size = data.len() as u64 + 4; // 4 for the checksum in packet_footer
    assert!(packet_size < 4096);

    writer.write_all(&startcode.to_be_bytes()[..])?;
    v(&mut writer, packet_size)?; // forward-ptr
    writer.write_all(data)?;
    writer.write_all(&crc32(data).to_be_bytes()[..])?; // checksum

    Ok(())
}

impl Muxer {
    #[instrument(name = "Muxer::new")]
    pub fn new(
        audio_rate: u64,
        width: u64,
        height: u64,
        fps: u64,
        pixel_format: PixelFormat,
        filename: &str,
        overwrite: bool,
        custom_ffmpeg_args: Option<&[&str]>,
    ) -> Result<Self, MuxerInitError> {
        let audio_only = filename.ends_with(".wav");
        #[rustfmt::skip]
        let mut args = vec![
            "-loglevel", "error",
            "-f", "nut",
            "-color_primaries", "bt709",
            "-color_trc", "bt709",
            "-colorspace", "bt709",
            "-chroma_sample_location", "center",
            "-color_range", "tv",
            "-i", "pipe:"
        ];

        let rate = audio_rate.to_string();
        if audio_only {
            args = vec![
                "-loglevel",
                "error",
                "-f",
                "s16le",
                "-ar",
                &rate,
                "-ac",
                "2",
                "-i",
                "pipe:",
            ];
        } else if pixel_format == PixelFormat::Rgb24Flipped {
            // RGB readback is bottom-up and full range. Match the Vulkan shader.
            args.extend_from_slice(&[
                "-vf",
                "vflip,scale=in_range=full:out_range=tv:out_color_matrix=bt709:out_h_chr_pos=128:out_v_chr_pos=128,format=yuv420p",
                "-colorspace", "bt709",
                "-color_range", "tv",
                "-chroma_sample_location", "center",
            ]);
        }

        if let Some(custom_ffmpeg_args) = custom_ffmpeg_args {
            args.extend_from_slice(custom_ffmpeg_args);
        } else if !audio_only {
            #[rustfmt::skip]
            args.extend_from_slice(&[
                "-c:v", "libx264",
                "-crf", "15",
                "-preset", "ultrafast",
            ]);
        }

        #[rustfmt::skip]
        args.extend_from_slice(&[
            "-movflags", "+faststart",
            if overwrite { "-y" } else { "-n" },
            filename,
        ]);

        let mut command = Command::new("ffmpeg");
        command
            .args(&args)
            .env_remove("LD_PRELOAD") // So there's no ld.so complaining in the output.
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        #[cfg(windows)]
        command.creation_flags(winapi::um::winbase::CREATE_NO_WINDOW);

        let mut child = info_span!("spawn")
            .in_scope(|| command.spawn())
            .map_err(MuxerInitError::FfmpegSpawn)?;
        // FFmpeg may stop reading stdin if its stderr pipe fills up.
        let stderr = child.stderr.take().unwrap();
        let stderr = match std::thread::Builder::new()
            .name("FFmpeg stderr".into())
            .spawn(move || read_tail(stderr))
        {
            Ok(thread) => thread,
            Err(err) => {
                let _ = child.wait();
                return Err(err.into());
            }
        };
        if audio_only {
            return Ok(Self {
                child,
                stderr,
                audio_only,
                video_pts: 0,
                audio_pts: 0,
            });
        }
        let mut writer = child.stdin.as_mut().unwrap();

        let header = (|| -> io::Result<()> {
            const MAIN_STARTCODE: u64 = 0x4e4d7a561f5f04ad;
            const STREAM_STARTCODE: u64 = 0x4e5311405bf2f9db;

            writer.write_all(b"nut/multimedia container\0")?;

            // Main header.
            let mut buf = Vec::new();
            v(&mut buf, 3)?; // version
            v(&mut buf, 2)?; // stream_count
            v(&mut buf, 65536)?; // max_distance
            v(&mut buf, 2)?; // time_base_count
            v(&mut buf, 1)?; // time_base_num
            v(&mut buf, fps)?; // time_base_denom
            v(&mut buf, 1)?; // time_base_num
            v(&mut buf, audio_rate)?; // time_base_denom

            for _ in 0..255 {
                // Not 256 because 'N' is skipped.
                v(&mut buf, 1 << 12)?; // tmp_flag = FLAG_CODED
                v(&mut buf, 0)?; // tmp_fields
            }

            v(&mut buf, 0)?; // header_count_minus1
            v(&mut buf, 0)?; // main_flags

            packet(&mut writer, MAIN_STARTCODE, &buf)?;

            // Stream header (video).
            buf.clear();
            v(&mut buf, 0)?; // stream_id
            v(&mut buf, 0)?; // stream_class = video
            vb(&mut buf, pixel_format.fourcc())?; // fourcc
            v(&mut buf, 0)?; // time_base_id
            v(&mut buf, 0)?; // msb_pts_shift
            v(&mut buf, 1)?; // max_pts_distance
            v(&mut buf, 0)?; // decode_delay
            v(&mut buf, 1)?; // stream_flags = FLAG_FIXED_FPS
            vb(&mut buf, &[])?; // codec_specific_data

            v(&mut buf, width)?; // width
            v(&mut buf, height)?; // height
            v(&mut buf, 1)?; // sample_width
            v(&mut buf, 1)?; // sample_height
            v(&mut buf, 2)?; // colorspace_type = narrow-range 709

            packet(&mut writer, STREAM_STARTCODE, &buf)?;

            // Stream header (audio).
            buf.clear();
            v(&mut buf, 1)?; // stream_id
            v(&mut buf, 1)?; // stream_class = audio
            vb(&mut buf, b"PSD\x10")?; // fourcc = little-endian signed interleaved 16-bit
            v(&mut buf, 1)?; // time_base_id
            v(&mut buf, 0)?; // msb_pts_shift
            v(&mut buf, 1)?; // max_pts_distance
            v(&mut buf, 0)?; // decode_delay
            v(&mut buf, 1)?; // stream_flags = FLAG_FIXED_FPS
            vb(&mut buf, &[])?; // codec_specific_data

            v(&mut buf, audio_rate)?; // samplerate_num
            v(&mut buf, 1)?; // samplerate_denom
            v(&mut buf, 2)?; // channel_count

            packet(&mut writer, STREAM_STARTCODE, &buf)?;

            Ok(())
        })();
        if let Err(err) = header {
            let _ = wait_and_drain(child, stderr);
            return Err(err.into());
        }

        Ok(Self {
            audio_only,
            child,
            stderr,
            video_pts: 0,
            audio_pts: 0,
        })
    }

    #[instrument(name = "Muxer::write_video_frame", skip_all)]
    pub fn write_video_frame(&mut self, data: &[u8]) -> Result<(), io::Error> {
        const SYNCPOINT_STARTCODE: u64 = 0x4e4be4adeeca4569;

        let mut writer = self.child.stdin.as_mut().unwrap();

        // Syncpoint.
        let mut buf = Vec::new();
        v(&mut buf, self.video_pts * 2)?; // global_key_pts
        v(&mut buf, 0)?; // back_ptr_div16, ???

        packet(&mut writer, SYNCPOINT_STARTCODE, &buf)?;

        // Video frame.
        buf.clear();
        buf.write_all(&[1])?; // frame_code

        let flags =
              (1 << 0) // FLAG_KEY
            | (1 << 3) // FLAG_CODED_PTS
            | (1 << 4) // FLAG_STREAM_ID
            | (1 << 5) // FLAG_SIZE_MSB
            | (1 << 6) // FLAG_CHECKSUM
            ;
        v(&mut buf, flags)?; // coded_flags
        v(&mut buf, 0)?; // stream_id
        v(&mut buf, self.video_pts + (1 << 0))?; // coded_pts = pts + (1 << msb_pts_shift)
        v(&mut buf, data.len() as u64)?; // data_size_msb

        writer.write_all(&buf)?;
        writer.write_all(&crc32(&buf).to_be_bytes()[..])?; // checksum

        {
            let _span = info_span!("write video data").entered();
            writer.write_all(data)?;
        }

        self.video_pts += 1;

        Ok(())
    }

    #[instrument(name = "Muxer::write_audio_frame", skip_all)]
    pub fn write_audio_frame(&mut self, data: &[u8]) -> Result<(), io::Error> {
        if self.audio_only {
            self.child.stdin.as_mut().unwrap().write_all(data)?;
            self.audio_pts += data.len() as u64 / 4;
            return Ok(());
        }
        const SYNCPOINT_STARTCODE: u64 = 0x4e4be4adeeca4569;

        let mut writer = self.child.stdin.as_mut().unwrap();

        // Syncpoint.
        let mut buf = Vec::new();
        v(&mut buf, self.audio_pts * 2 + 1)?; // global_key_pts
        v(&mut buf, 0)?; // back_ptr_div16, ???

        packet(&mut writer, SYNCPOINT_STARTCODE, &buf)?;

        // Audio frame.
        buf.clear();
        buf.write_all(&[1])?; // frame_code

        let flags =
              (1 << 0) // FLAG_KEY
            | (1 << 3) // FLAG_CODED_PTS
            | (1 << 4) // FLAG_STREAM_ID
            | (1 << 5) // FLAG_SIZE_MSB
            | (1 << 6) // FLAG_CHECKSUM
            ;
        v(&mut buf, flags)?; // coded_flags
        v(&mut buf, 1)?; // stream_id
        v(&mut buf, self.audio_pts + (1 << 0))?; // coded_pts = pts + (1 << msb_pts_shift)
        v(&mut buf, data.len() as u64)?; // data_size_msb

        writer.write_all(&buf)?;
        writer.write_all(&crc32(&buf).to_be_bytes()[..])?; // checksum
        writer.write_all(data)?;

        let samples = data.len() as u64 / 4; // 1 sample is 2×i16
        self.audio_pts += samples;

        Ok(())
    }

    /// Waits for the child process to exit and returns its output.
    #[instrument(name = "Muxer::close", skip_all)]
    pub fn close(self) -> io::Result<String> {
        let frames = self.video_pts;
        let samples = self.audio_pts;
        let output = wait_and_drain(self.child, self.stderr)?;
        let diagnostics = String::from_utf8_lossy(&output.stderr);
        check_output(
            output.status.success(),
            if self.audio_only { samples } else { frames },
            samples,
        )
        .map_err(|why| io::Error::other(format!("{why} ({}) {diagnostics}", output.status)))?;
        Ok(format!(
            "Recording finalized ({frames} frames, {samples} stereo samples).\n{diagnostics}"
        ))
    }
}

fn check_output(success: bool, frames: u64, _samples: u64) -> Result<(), &'static str> {
    if !success {
        return Err("FFmpeg failed");
    }
    if frames == 0 {
        return Err("No media written");
    }
    Ok(())
}

#[test]
fn failed_trailer_and_empty_recording_are_errors() {
    assert!(check_output(false, 60, 22050).is_err());
    assert!(check_output(true, 0, 0).is_err());
    assert!(check_output(true, 60, 22050).is_ok());
}

fn read_tail(mut stream: impl io::Read) -> io::Result<Vec<u8>> {
    const LIMIT: usize = 64 * 1024;
    let mut tail = std::collections::VecDeque::with_capacity(LIMIT);
    let mut buf = [0; 8192];
    loop {
        let len = match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        tail.drain(..(tail.len() + len).saturating_sub(LIMIT));
        tail.extend(&buf[..len]);
    }
    Ok(tail.into())
}

fn wait_and_drain(
    child: Child,
    reader: std::thread::JoinHandle<io::Result<Vec<u8>>>,
) -> io::Result<std::process::Output> {
    let output = child.wait_with_output();
    let stderr = reader
        .join()
        .map_err(|_| io::Error::other("FFmpeg reader panicked"))??;
    Ok(std::process::Output { stderr, ..output? })
}

#[test]
fn diagnostics_keep_the_end_of_a_long_stream() {
    let mut input = vec![b'X'; 200_000];
    input.extend_from_slice(b"trailer failure");
    let tail = read_tail(&input[..]).unwrap();
    assert_eq!(tail.len(), 65536);
    assert!(tail.ends_with(b"trailer failure"));
}
