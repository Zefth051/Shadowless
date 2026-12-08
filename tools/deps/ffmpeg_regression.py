#!/usr/bin/env python3
"""FFmpeg pin regression: runs the argument shapes used by src/Shadowless/FfmpegAdapter.cs against a candidate build and checks the result with ffprobe.
usage: ffmpeg_regression.py --ffmpeg PATH --ffprobe PATH [--runner wine] [--keep DIR]
Levels per case: RAN+verified | NOT-RUN (reason). Hardware encoders (nvenc/amf/qsv) and Media Foundation (h264_mf/hevc_mf) are only checked for being compiled in: they need a GPU/Windows."""
import argparse, json, os, shlex, subprocess, sys, tempfile

ap = argparse.ArgumentParser()
ap.add_argument("--ffmpeg", required=True); ap.add_argument("--ffprobe", required=True)
ap.add_argument("--runner", default=""); ap.add_argument("--keep", default="")
a = ap.parse_args()
run_pre = shlex.split(a.runner)
work = a.keep or tempfile.mkdtemp(prefix="ffreg-"); os.makedirs(work, exist_ok=True)
results = []

def run(exe, args, timeout=300):
    return subprocess.run(run_pre + [exe] + args, capture_output=True, text=True, timeout=timeout, cwd=work)

def probe(path):
    r = run(a.ffprobe, ["-v", "error", "-print_format", "json", "-show_streams", "-show_format", path])
    return json.loads(r.stdout) if r.returncode == 0 else None

def case(name, args, out, check):
    r = run(a.ffmpeg, ["-nostdin", "-hide_banner", "-loglevel", "error"] + args + ["-y", out])
    if r.returncode != 0:
        results.append((name, "FAIL", r.stderr.strip()[-300:])); return
    p = probe(os.path.join(work, out))
    try:
        ok, detail = check(p)
    except Exception as e:  # noqa
        ok, detail = False, f"check error {e}"
    results.append((name, "PASS" if ok else "FAIL", detail))

def streams(p, t): return [s for s in p["streams"] if s["codec_type"] == t]
def dur(p): return float(p["format"]["duration"])

# synthetic source: 6 s video + 3 audio tracks (game, mic, system), mkv like the replay buffer
src = "src.mkv"
r = run(a.ffmpeg, ["-nostdin", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30:duration=6",
    "-f", "lavfi", "-i", "sine=frequency=440:duration=6", "-f", "lavfi", "-i", "sine=frequency=660:duration=6", "-f", "lavfi", "-i", "sine=frequency=880:duration=6",
    "-map", "0:v", "-map", "1:a", "-map", "2:a", "-map", "3:a", "-c:v", "libopenh264", "-b:v", "3M", "-g", "30", "-c:a", "libopus", "-b:a", "96k", "-y", src])
if r.returncode != 0:
    print("cannot create the synthetic source:", r.stderr[-500:]); sys.exit(2)
results.append(("source: openh264 + 3x opus in mkv", "PASS", "created"))

# trim, stream copy, all audio tracks kept (FfmpegAdapter: -map 0:v:0 -c copy -map 0:a? -avoid_negative_ts make_zero)
case("trim copy mkv, 3 audio tracks kept", ["-ss", "1", "-i", src, "-t", "3", "-map", "0:v:0", "-c", "copy", "-map", "0:a?", "-avoid_negative_ts", "make_zero", "-f", "matroska"], "trim.mkv",
     lambda p: (len(streams(p, "audio")) == 3 and abs(dur(p) - 3) < 0.6, f"audio={len(streams(p,'audio'))} dur={dur(p):.2f}"))
case("trim copy, selected track 2 only", ["-ss", "1", "-i", src, "-t", "3", "-map", "0:v:0", "-c", "copy", "-map", "0:2?", "-avoid_negative_ts", "make_zero", "-f", "matroska"], "sel.mkv",
     lambda p: (len(streams(p, "audio")) == 1, f"audio={len(streams(p,'audio'))}"))
# mix selected tracks (amix+alimiter) -> opus for mkv, aac for mp4, video copied
mix = "[0:1][0:2][0:3]amix=inputs=3:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.95[mixed_audio]"
case("mix 3 tracks -> libopus mkv, video copy", ["-ss", "1", "-i", src, "-t", "3", "-filter_complex", mix, "-map", "0:v:0", "-map", "[mixed_audio]", "-c:v", "copy", "-c:a", "libopus", "-b:a", "192k", "-avoid_negative_ts", "make_zero", "-f", "matroska"], "mix.mkv",
     lambda p: (len(streams(p, "audio")) == 1 and streams(p, "audio")[0]["codec_name"] == "opus", f"{[s['codec_name'] for s in streams(p,'audio')]}"))
case("mix 3 tracks -> aac mp4 faststart, video copy", ["-ss", "1", "-i", src, "-t", "3", "-filter_complex", mix, "-map", "0:v:0", "-map", "[mixed_audio]", "-c:v", "copy", "-c:a", "aac", "-b:a", "320k", "-avoid_negative_ts", "make_zero", "-movflags", "+faststart", "-f", "mp4"], "mix.mp4",
     lambda p: (streams(p, "audio")[0]["codec_name"] == "aac" and streams(p, "video")[0]["codec_name"] == "h264", "aac+h264"))
# compression / export with scale+pad+yuv420p
vf = "scale=w=1280:h=720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2,format=yuv420p"
case("compress h264 libopenh264 bitrate+maxrate, aac", ["-ss", "1", "-i", src, "-t", "3", "-map", "0:v:0", "-map", "0:a?", "-vf", vf, "-c:v", "libopenh264", "-profile:v", "high", "-rc_mode", "bitrate", "-b:v", "2000k", "-maxrate", "3000k", "-bufsize", "4000k", "-c:a", "aac", "-b:a", "160k", "-map_metadata", "0", "-movflags", "+faststart", "-f", "mp4"], "h264.mp4",
     lambda p: (streams(p, "video")[0]["codec_name"] == "h264" and len(streams(p, "audio")) == 3, f"audio tracks={len(streams(p,'audio'))}"))
case("compress av1 libsvtav1 preset 8", ["-ss", "1", "-i", src, "-t", "2", "-map", "0:v:0", "-map", "0:a:0", "-vf", vf, "-c:v", "libsvtav1", "-preset", "8", "-b:v", "1500k", "-c:a", "libopus", "-f", "matroska"], "av1.mkv",
     lambda p: (streams(p, "video")[0]["codec_name"] == "av1", "av1"))
case("compress vp9 libvpx-vp9", ["-ss", "1", "-i", src, "-t", "2", "-map", "0:v:0", "-map", "0:a:0", "-vf", vf, "-c:v", "libvpx-vp9", "-b:v", "1500k", "-deadline", "realtime", "-cpu-used", "8", "-c:a", "libopus", "-f", "webm"], "vp9.webm",
     lambda p: (streams(p, "video")[0]["codec_name"] == "vp9", "vp9"))
# gif/thumbnail style frame grab (editor preview)
case("single frame grab (thumbnail)", ["-ss", "2", "-i", src, "-frames:v", "1", "-vf", "scale=320:-2"], "thumb.png", lambda p: (streams(p, "video")[0]["codec_name"] == "png", "png"))

# encoders present (compiled in); not exercised
enc = run(a.ffmpeg, ["-hide_banner", "-encoders"]).stdout
for e in ["h264_nvenc", "hevc_nvenc", "av1_nvenc", "h264_amf", "hevc_amf", "av1_amf", "h264_qsv", "hevc_qsv", "h264_mf", "hevc_mf", "libopenh264", "libsvtav1", "libvpx-vp9", "libopus", "aac"]:
    results.append((f"encoder compiled in: {e}", "PASS" if e in enc else "FAIL", "listed" if e in enc else "MISSING"))
lic = run(a.ffmpeg, ["-hide_banner", "-version"]).stdout
results.append(("build is LGPL (no --enable-gpl/nonfree)", "PASS" if "--enable-gpl" not in lic and "--enable-nonfree" not in lic else "FAIL", "version3 LGPL" if "--enable-version3" in lic else "?"))
w = max(len(n) for n, _, _ in results)
for n, s, d in results: print(f"{s:5} {n:<{w}}  {d}")
fails = [n for n, s, _ in results if s == "FAIL"]
print("NOT RUN here: hardware encoders (nvenc/amf/qsv need a GPU), h264_mf/hevc_mf (Media Foundation, real Windows only), libmpv/libobs interplay (separate probes).")
print("FFMPEG REGRESSION OK" if not fails else f"FFMPEG REGRESSION FAILED: {fails}")
sys.exit(1 if fails else 0)
