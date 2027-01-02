//! What the buffer's file saves and costs, in real time: pictures of the size a 1080p60 recording at 11.25 Mbit/s has go
//! into a recorder for a little longer than the clip length. Nothing is captured or encoded.
use dc_clips::{ClipMetadata, DiskPlace, standalone};
use std::time::{Duration, Instant};

/// This process, asked of the system: private memory, bytes written, and processor time in ms.
#[cfg(windows)]
fn process() -> [f64; 3] {
    let script = format!(
        "$p = Get-CimInstance Win32_Process -Filter 'ProcessId={0}'; $q = Get-Process -Id {0}; \
         \"$($q.PrivateMemorySize64) $($p.WriteTransferCount) $([long]$q.TotalProcessorTime.TotalMilliseconds)\"",
        std::process::id()
    );
    let out = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let mut numbers = text.split_whitespace().map(|number| number.parse().unwrap());
    [(); 3].map(|()| numbers.next().unwrap())
}

/// `CLIPS_LENGTH` is the clip length in seconds (120), `CLIPS_DISK=0` keeps everything in memory.
#[cfg(windows)]
#[test]
#[ignore = "takes as long as the clip length"]
fn a_long_recording_in_real_time() {
    const MIB: f64 = 1_048_576.0;
    let setting = |name: &str, or: u64| std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(or);
    let (length, disk) = (setting("CLIPS_LENGTH", 120), setting("CLIPS_DISK", 1) != 0);
    let folder = std::env::temp_dir().join(format!("dc-clips-use-{}", std::process::id()));
    let recorder = standalone();
    recorder.configure(true, length * 1_000);
    recorder.set_disk(disk.then(|| DiskPlace { folder: folder.clone(), free: |_| Ok(u64::MAX) }));
    let tap = recorder.attach();
    let mut generator = dc_media::synthetic::Generator::new(320, 180, 10, 400_000).unwrap();
    let keyframe = generator.next(true).unwrap().unwrap().data;
    drop(generator);
    let before = process();
    println!("length {length} s, disk {disk}: {:.1} MiB before", before[0] / MIB);
    let (began, mut state) = (Instant::now(), 0x9E37_79B9u32);
    let mut waits = Vec::new();
    for index in 0..(length + 10) * 60 {
        std::thread::sleep(Duration::from_micros(index * 16_667).saturating_sub(began.elapsed()));
        let sync = index % 120 == 0;
        let mut data = if sync { keyframe.clone() } else { vec![0, 0, 0, 1, 0x41] };
        // 23 437 bytes in the middle, a keyframe six times as much as the others.
        let size = if sync { 135_000 } else { 22_500 };
        while data.len() < size {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            data.extend_from_slice(&(state | 0x0101_0101).to_le_bytes());
        }
        let frame = dc_media::EncodedFrame {
            data,
            keyframe: sync,
            timestamp: (index * 1_500) as u32,
            codec: dc_media::VideoCodec::H264,
        };
        let pushed = Instant::now();
        tap.push_video(&frame);
        waits.push(pushed.elapsed().as_micros());
    }
    let (after, held, used) = (process(), recorder.held().0, recorder.disk_use());
    waits.sort_unstable();
    println!(
        "recorded: private {:.1} MiB (+{:.1}); video in memory {:.1} MiB, in the file {:.1} MiB, {:?}",
        after[0] / MIB,
        (after[0] - before[0]) / MIB,
        held as f64 / MIB,
        used.bytes as f64 / MIB,
        used.trouble
    );
    println!(
        "written {:.1} MiB, processor {} ms, a push took {} us (middle), {} us (1 in 1000), {} us (longest)",
        (after[1] - before[1]) / MIB,
        after[2] - before[2],
        waits[waits.len() / 2],
        waits[waits.len() * 999 / 1_000],
        waits[waits.len() - 1]
    );
    let path = std::env::temp_dir().join(format!("dc-clips-use-{}.mp4", std::process::id()));
    let mut meta = ClipMetadata::new_manual("1".into(), 1, String::new(), Vec::new());
    let saving = Instant::now();
    let snapshot = recorder.snapshot().unwrap();
    let cut = saving.elapsed();
    let size = snapshot.write(&path, &mut meta).unwrap();
    println!("saved {:.1} MiB in {:.0?}, of which the cut {cut:.1?}", size as f64 / MIB, saving.elapsed());
    drop(snapshot);
    std::fs::remove_file(&path).unwrap();
    let made = folder.exists();
    tap.finish();
    std::thread::sleep(Duration::from_secs(1));
    let end = process();
    println!("stopped: private {:.1} MiB; folder was there: {made}, is there: {}", end[0] / MIB, folder.exists());
}
