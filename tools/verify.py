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


def verify(session):
    setup = load_json(session / "setup.json")
    meta = load_json(session / "meta.json")
    frequency = setup["clock"]["qpc_frequency"]
    errors = []
    counts = Counter()
    last_qpc = {}
    first_qpc = {}
    backwards = Counter()
    captured = []
    bad_frame_indices = 0
    audio_discontinuities = 0
    audio_timestamp_errors = 0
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

    streams, packets = read_media(session / "recording_000.mkv")
    video = streams.get("video", {})
    video_packets = sorted(packets.get(video.get("index"), []))
    if not captured or bad_frame_indices or len(captured) != meta["video_frames"]:
        errors.append("Video frame table is empty or has missing indices")
    if len(video_packets) != len(captured):
        errors.append(f"Video packets {len(video_packets)} differ from frame events {len(captured)}")
    if video.get("codec_name") != setup["video"]["codec"]:
        errors.append("Unexpected video codec")
    if any((width, height) != (video.get("width"), video.get("height")) for _, width, height in captured):
        errors.append("Video dimensions differ from the capture frame table")

    origin = meta["media_start_qpc"]
    if video_packets and captured:
        video_error = max(
            abs(pts - (ticks - origin) / frequency)
            for (pts, _), (ticks, _, _) in zip(video_packets, captured)
        )
        print(f"Maximum video PTS difference {video_error * 1000:.2f} ms")
        if video_error > 0.002:
            errors.append("Video PTS differs from capture time by more than 2 ms")

    audio = streams.get("audio")
    audio_start = meta["audio_start_qpc"]
    if audio is None or audio_start is None:
        if (audio is None) != (audio_start is None):
            errors.append("Audio track and metadata disagree")
        else:
            print("No timestamped loopback audio packets")
    else:
        sample_rate = setup["audio"]["sample_rate"]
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

    for topic, name in [("/video/frame", "Capture"), ("/game/present", "Present calls")]:
        if counts[topic] > 1 and (span := last_qpc[topic] - first_qpc[topic]) > 0:
            rate = (counts[topic] - 1) * frequency / span
            print(f"{name} {rate:.1f}/s ({counts[topic]} events)")
            if topic == "/video/frame" and rate < 119.5:
                print("Below the 120 fps capture target")
    if not counts["/game/present"]:
        print("No DXGI/D3D9 Present events")
    if audio_discontinuities:
        errors.append(f"WASAPI discontinuities {audio_discontinuities}")
    print(f"Video frames {len(captured)}, audio blocks {counts['/audio/block']}")
    print(f"Input events {sum(count for topic, count in counts.items() if topic.startswith('/input/'))}")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("session", type=Path)
    args = parser.parse_args()
    try:
        errors = verify(args.session)
    except subprocess.CalledProcessError as error:
        print(f"ffprobe failed: {error.stderr.strip()}", file=sys.stderr)
        return 1
    except (OSError, EOFError, ValueError, KeyError, McapError) as error:
        print(f"Could not read session: {error}", file=sys.stderr)
        return 1
    for error in errors:
        print(f"FAIL {error}", file=sys.stderr)
    return int(bool(errors))


if __name__ == "__main__":
    sys.exit(main())
