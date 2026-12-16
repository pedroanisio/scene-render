"""Compare two local Scene Render builds on the same software adapter and single-output XML."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import resource
from statistics import mean
import subprocess
import time


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("before", type=Path)
    p.add_argument("after", type=Path)
    p.add_argument("xml", type=Path)
    p.add_argument("output_dir", type=Path)
    p.add_argument("--output", default="master")
    p.add_argument("--first", type=int, default=24)
    p.add_argument("--frames", type=int, default=48)
    p.add_argument("--fps", type=int, default=24)
    args = p.parse_args()
    dest = args.output_dir.resolve()
    dest.mkdir(parents=True, exist_ok=False)
    scene = args.xml.resolve()
    env = dict(os.environ)
    env.pop("SR_CPU_PROFILE", None)
    stop = args.first + args.frames
    summary = dict(before=digest(args.before), after=digest(args.after), xml=digest(scene),
                   cpus=sorted(os.sched_getaffinity(0)), first=args.first, frames=args.frames,
                   fps=args.fps, encode=[], bench={}, ssim={})
    modes = ["before", "adaptive", "planar", "fast"]

    def run(mode, tag, cmd):
        prog = args.before if mode == "before" else args.after
        flags = [] if mode in ("before", "default") else ["--cpu-profile", mode]
        t, c = time.perf_counter(), cpu()
        r = subprocess.run([str(prog.resolve()), *flags, *cmd], env=env, capture_output=True, text=True)
        wall, cost = time.perf_counter() - t, cpu() - c
        (dest / (tag + ".log")).write_text(r.stderr)
        (dest / (tag + ".txt")).write_text(r.stdout)
        r.check_returncode()
        return r, wall, cost

    def save():
        (dest / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")

    # Warm each pipeline before measuring fresh CLI processes. Never run two tests concurrently.
    for mode in modes + ["default"]:
        print("warm", mode, flush=True)
        run(mode, "warm-" + mode, ["render", str(scene), "--bench", "--frame", str(args.first)])
    for rep, order in enumerate([modes + ["default"], list(reversed(modes))]):
        for mode in order:
            tag = f"{mode}-{rep}"
            output = dest / (tag + ".mp4")
            _, wall, cost = run(mode, tag, ["encode", str(scene), "--output", args.output,
                "--start", str(args.first / args.fps), "--end", str(stop / args.fps),
                "--parallel", "1", "-o", str(output)])
            stream = json.loads(subprocess.check_output(["ffprobe", "-v", "error", "-select_streams", "v:0",
                "-show_entries", "stream=width,height,nb_frames,r_frame_rate,codec_name", "-of", "json", str(output)]))["streams"][0]
            if int(stream["nb_frames"]) != args.frames or stream["r_frame_rate"] != f"{args.fps}/1":
                raise ValueError(stream)
            if summary["encode"] and summary["encode"][0]["stream"] != stream:
                raise ValueError("stream settings changed")
            row = dict(mode=mode, rep=rep, wall_s=wall, cpu_s=cost, sha256=digest(output), stream=stream)
            summary["encode"].append(row)
            print(tag, round(wall, 3), round(cost, 3), row["sha256"][:10], flush=True)
            save()
    for mode in modes:
        r, _, _ = run(mode, "profile-" + mode, ["render", str(scene), "--frames",
            f"{args.first}..{stop}", "--bench", "--stats", "--json"])
        b = json.loads(r.stdout)["result"]
        if mode != "before" and b["cpu_profile"] != mode:
            raise RuntimeError("profile inactive: check the software adapter")
        if b["frames"] != args.frames or b.get("unsupported"):
            raise ValueError(b)
        if mode != "before" and b["adapter"] != summary["bench"]["before"]["adapter"]:
            raise RuntimeError("adapter changed")
        samples = [json.loads(l) for l in r.stderr.splitlines() if l.startswith('{"frame"')]
        if len(samples) != args.frames:
            raise ValueError("missing per-frame statistics")
        totals = {}
        for s in samples:
            for ps in (s.get("gpu") or {}).get("passes", []):
                name = ps["label"]
                totals[name] = totals.get(name, 0) + ps["ms"]
        b["passes_mean_ms"] = {k: v / len(samples) for k, v in totals.items()}
        summary["bench"][mode] = b
        print("bench", mode, b["median_ms"], b["passes_mean_ms"], flush=True)
        save()
    for mode in modes[1:] + ["default"]:
        r = subprocess.run(["ffmpeg", "-nostdin", "-hide_banner", "-i", str(dest / "before-0.mp4"),
                            "-i", str(dest / f"{mode}-0.mp4"), "-filter_complex", "ssim", "-f", "null", "-"],
                            capture_output=True, text=True, check=True)
        summary["ssim"][mode] = float(re.findall(r"All:([0-9.]+)", r.stderr)[-1])
    for mode in modes:
        rows = [x for x in summary["encode"] if x["mode"] == mode]
        summary["bench"][mode]["encode_mean_s"] = mean(x["wall_s"] for x in rows)
    save()
    print("SSIM", summary["ssim"], flush=True)


if __name__ == "__main__":
    main()
