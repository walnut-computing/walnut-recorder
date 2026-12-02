"""Check a finalized Walnut Recorder session with Python MCAP and ffprobe."""

import argparse
from collections import Counter, defaultdict
import json
from pathlib import Path
import subprocess
import sys

from mcap.exceptions import McapError
from mcap.reader import make_reader


def load_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def read_media(path):
    result = subprocess.run(
        [
            "ffprobe", "-v", "error", "-show_streams", "-show_packets",
            "-show_entries",
            "stream=index,codec_type,codec_name,width,height,channels,sample_rate:"
            "packet=stream_index,pts_time,duration_time",
            "-of", "json", str(path),
        ],
        check=True, capture_output=True, text=True,
    )
    media = json.loads(result.stdout)
    streams = {stream["codec_type"]: stream for stream in media["streams"]}
    packets = defaultdict(list)
    for packet in media.get("packets", []):
        if "pts_time" in packet:
            packets[packet["stream_index"]].append(
                (float(packet["pts_time"]), float(packet.get("duration_time", 0)))
            )
    return streams, packets


def check_black_frames(path):
    result = subprocess.run(
        [
            "ffmpeg", "-v", "error", "-nostdin", "-i", str(path), "-map", "0:v:0",
            "-vf", "scale=160:90,format=yuv420p,signalstats,"
            "metadata=mode=print:key=lavfi.signalstats.YMAX:file=-",
            "-fps_mode", "passthrough", "-enc_time_base", "1:1000", "-f", "null", "-",
        ],
        check=True, capture_output=True, text=True,
    )
    prefix = "lavfi.signalstats.YMAX="
    levels = [
        int(line[len(prefix):]) for line in result.stdout.splitlines() if line.startswith(prefix)
    ]
    if not levels:
        return ["Black-frame check did not decode any video frames"]
    black = sum(level <= 20 for level in levels)
    print(f"Nearly black decoded frames {black}/{len(levels)}")
    return [f"Unexpected nearly black video frames: {black}"] if black else []


def verify(session, expect_no_black_frames=False):
    setup = load_json(session / "setup.json")
    meta = load_json(session / "meta.json")
    frequency = setup["clock"]["qpc_frequency"]
    errors = [
        f"{stream}: {error}" for stream, stream_errors in meta.get("stream_errors", {}).items()
        for error in stream_errors
    ]
    mux_status = meta.get("mux_status", "complete")
    if mux_status != "complete":
        errors.append(f"MKV finalization status {mux_status}")
        if meta.get("mux_error"):
            errors.append(meta["mux_error"])
        return errors
    tracks = meta.get("mux_tracks", {"video": True, "audio": meta["audio_start_qpc"] is not None})
    counts = Counter()
    last_qpc = {}
    first_qpc = {}
    backwards = Counter()
    captured = []
    bad_frame_indices = 0
    audio_discontinuities = 0
    audio_timestamp_errors = 0
    audio_source_end = None
    audio_offset_error = 0.0
    audio_start = meta["audio_start_qpc"]
    sample_rate = setup.get("audio", {}).get("sample_rate")
    overflows = None

    with (session / "events_000.mcap").open("rb") as file:
        reader = make_reader(file, validate_crcs=True)
        for _, channel, message in reader.iter_messages(log_time_order=False):
            event = json.loads(message.data)
            topic = channel.topic
            ticks = event["t_qpc"]
            counts[topic] += 1
            if topic == "/audio/block":
                audio_discontinuities += event["discontinuity"]
                audio_timestamp_errors += event["timestamp_error"]
                if event["first_sample_qpc"] is None:
                    continue
                if tracks["audio"] and audio_start is not None and sample_rate:
                    source_start = (event["first_sample_qpc"] - audio_start) / frequency
                    source_end = source_start + event["samples"] / sample_rate
                    audio_source_end = max(audio_source_end, source_end) if audio_source_end is not None else source_end
                    output = event.get("output_sample_offset")
                    if output is not None:
                        expected = source_start + event["skipped_samples"] / sample_rate
                        audio_offset_error = max(audio_offset_error, abs(output / sample_rate - expected))
            if topic == "/game/present":
                # ETW may deliver records out of timestamp order. Only the span is needed for rate.
                first_qpc[topic] = min(first_qpc.get(topic, ticks), ticks)
                last_qpc[topic] = max(last_qpc.get(topic, ticks), ticks)
                continue
            first_qpc.setdefault(topic, ticks)
            if ticks < last_qpc.get(topic, ticks):
                backwards[topic] += 1
            last_qpc[topic] = ticks

            if topic == "/video/frame":
                bad_frame_indices += event["frame_idx"] != len(captured)
                captured.append((ticks, event["width"], event["height"]))
            elif topic == "/system/drops":
                overflows = event["queue_overflows"]

    if backwards:
        errors.append(f"QPC went backwards {dict(backwards)}")
    if overflows != 0 or meta["queue_overflows"] != 0:
        errors.append(f"Event queue overflows {overflows}, metadata {meta['queue_overflows']}")
    if meta["etw_events_lost"]:
        errors.append(f"Lost ETW events {meta['etw_events_lost']}")
    if audio_timestamp_errors:
        errors.append(f"Invalid WASAPI timestamps {audio_timestamp_errors}")

    media_path = session / "recording_000.mkv"
    streams, packets = read_media(media_path)
    if expect_no_black_frames:
        if "video" in streams:
            errors.extend(check_black_frames(media_path))
        else:
            errors.append("No video track to check for black frames")
    origin = meta["media_start_qpc"]
    video = streams.get("video")
    if (video is not None) != tracks["video"]:
        errors.append("Video track and metadata disagree")
    elif video is not None:
        video_packets = sorted(packets.get(video["index"], []))
        if not captured or bad_frame_indices or len(captured) != meta["video_frames"]:
            errors.append("Video frame table is empty or has missing indices")
        if len(video_packets) != len(captured):
            errors.append(f"Video packets {len(video_packets)} differ from frame events {len(captured)}")
        if video["codec_name"] != setup["video"]["codec"]:
            errors.append("Unexpected video codec")
        if any((width, height) != (video["width"], video["height"]) for _, width, height in captured):
            errors.append("Video dimensions differ from the capture frame table")
        if video_packets and captured:
            video_error = max(
                abs(pts - (ticks - origin) / frequency)
                for (pts, _), (ticks, _, _) in zip(video_packets, captured)
            )
            print(f"Maximum video PTS difference {video_error * 1000:.2f} ms")
            if video_error > 0.002:
                errors.append("Video PTS differs from capture time by more than 2 ms")

    audio = streams.get("audio")
    if (audio is not None) != tracks["audio"]:
        errors.append("Audio track and metadata disagree")
    elif audio is None:
        print("No loopback audio track")
    elif audio_start is None or not sample_rate:
        errors.append("Audio track has no clock or sample-rate metadata")
    else:
        if (audio["codec_name"] != "flac" or audio["channels"] != setup["audio"]["channels"]
                or int(audio["sample_rate"]) != sample_rate):
            errors.append("FLAC codec, channel count or sample rate differs from setup")
        audio_packets = packets[audio["index"]]
        if not audio_packets:
            errors.append("Audio track has no packets")
        else:
            start = (audio_start - origin) / frequency
            end = start + meta["audio_samples_per_channel"] / sample_rate
            actual_start = min(pts for pts, _ in audio_packets)
            actual_end = max(pts + duration for pts, duration in audio_packets)
            audio_error = max(abs(start - actual_start), abs(end - actual_end))
            print(f"Maximum audio boundary difference {audio_error * 1000:.2f} ms")
            if audio_error > 0.010:
                errors.append("Audio track boundaries differ from metadata by more than 10 ms")
            if audio_source_end is None:
                errors.append("No timestamped WASAPI blocks for audio track")
            elif abs(start + audio_source_end - actual_end) > 0.010:
                errors.append("Audio track end differs from WASAPI packet timestamps by more than 10 ms")
            if audio_offset_error > 0.010:
                errors.append("Written audio blocks differ from WASAPI timestamps by more than 10 ms")

    for topic, name in [("/video/frame", "Capture"), ("/game/present", "Present calls")]:
        if counts[topic] > 1 and (span := last_qpc[topic] - first_qpc[topic]) > 0:
            rate = (counts[topic] - 1) * frequency / span
            print(f"{name} {rate:.1f}/s ({counts[topic]} events)")
            if topic == "/video/frame":
                config = setup.get("video", {})
                target = min(config.get("nominal_fps", 120), config.get("max_fps") or float("inf"))
                if rate < target - 0.5:
                    print(f"Below the {target:g} fps capture target")
    if not counts["/game/present"]:
        print("No DXGI/D3D9 Present events")
    if audio_discontinuities:
        errors.append(f"WASAPI discontinuities {audio_discontinuities}")
    if dropped := meta.get("video_frames_dropped", 0):
        print(f"Video frames dropped before encoding: {dropped}")
    if skipped := meta.get("video_frames_skipped_by_rate_limit", 0):
        print(f"Video frames skipped by frame-rate limit: {skipped}")
    print(f"Video frames {len(captured)}, audio blocks {counts['/audio/block']}")
    print(f"Input events {sum(count for topic, count in counts.items() if topic.startswith('/input/'))}")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("session", type=Path)
    parser.add_argument(
        "--expect-no-black-frames", action="store_true",
        help="Decode video and reject nearly black frames in a controlled test scene",
    )
    args = parser.parse_args()
    try:
        errors = verify(args.session, args.expect_no_black_frames)
    except subprocess.CalledProcessError as error:
        print(f"{error.cmd[0]} failed: {error.stderr.strip()}", file=sys.stderr)
        return 1
    except (OSError, EOFError, ValueError, KeyError, McapError) as error:
        print(f"Could not read session: {error}", file=sys.stderr)
        return 1
    for error in errors:
        print(f"FAIL {error}", file=sys.stderr)
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(main())
