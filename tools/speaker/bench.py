#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
# SPDX-FileCopyrightText: 2026 Guy Dahan
"""Silent ARM64 speaker worker benchmark on OpenSLR LibriSpeech test-clean (CC BY 4.0).

Download and extract test-clean.tar.gz from https://www.openslr.org/12/.
The archive MD5 published by OpenSLR is 32fa31d27d2e1cad72775fee3f4849a9.
"""

import argparse
from array import array
import io
import itertools
import json
import math
from pathlib import Path
import resource
import statistics
import subprocess
import time
import wave

MODEL = "3dspeaker-campplus-zh-en-v1"
DIMENSIONS = 192
CLIPS_PER_READER = 5
PCM_SIZE = 4 * 16000 * 2
SOURCE = "https://www.openslr.org/12/"


def audio_clips(root):
    for reader in sorted(root.iterdir()):
        if not reader.is_dir():
            continue
        clips = []
        # One file per chapter before reuse where the reader has fewer chapters.
        chapters = [sorted(p.glob("*.flac")) for p in sorted(reader.iterdir()) if p.is_dir()]
        for round_files in itertools.zip_longest(*chapters):
            for source in filter(None, round_files):
                wav = subprocess.run(
                    ["ffmpeg", "-nostdin", "-v", "error", "-i", str(source), "-t", "4",
                     "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le", "-f", "wav", "-"],
                    check=True, capture_output=True, timeout=10,
                ).stdout
                with wave.open(io.BytesIO(wav)) as stream:
                    pcm = stream.readframes(4 * 16000)
                if len(pcm) == PCM_SIZE:
                    clips.append((source.parent.name, pcm))
                    if len(clips) == CLIPS_PER_READER:
                        break
            if len(clips) == CLIPS_PER_READER:
                break
        if len(clips) == CLIPS_PER_READER:
            yield reader.name, clips


def inference(worker, pcm):
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.perf_counter()
    result = subprocess.run([str(worker)], input=pcm, capture_output=True, timeout=30)
    wall_ms = (time.perf_counter() - start) * 1000
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu_ms = 1000 * (after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime)
    if result.returncode == 2 and not result.stdout:
        return None, wall_ms, cpu_ms
    if result.returncode:
        raise RuntimeError(f"Worker exited {result.returncode}: {result.stderr.decode(errors='replace')}")
    payload = json.loads(result.stdout)
    embedding = payload["embedding"]
    if payload["model"] != MODEL or len(embedding) != DIMENSIONS or not all(
        math.isfinite(x) for x in embedding
    ) or abs(math.fsum(x * x for x in embedding) - 1) > 0.001:
        raise ValueError("Worker violated the embedding contract")
    return embedding, wall_ms, cpu_ms


def cosine(left, right):
    return math.fsum(x * y for x, y in zip(left, right, strict=True))


def mix(left, right, left_gain, right_gain):
    return array("h", (int(x * left_gain + y * right_gain) for x, y in
                       zip(array("h", left), array("h", right), strict=True))).tobytes()


def summary(values):
    ranks = sorted(values)
    return dict(n=len(ranks), min=ranks[0], median=statistics.median(ranks),
                p95=ranks[math.ceil(.95 * len(ranks)) - 1], max=ranks[-1])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("worker", type=Path)
    parser.add_argument("test_clean", type=Path)
    parser.add_argument("--negative-control", action="store_true",
                        help="Expect an explicit wrong result for silence, proving the gate can fail.")
    parser.add_argument("--embedding-output", type=Path,
                        help="Write public-corpus vectors and chapter labels for policy replay.")
    parser.add_argument("--mixed-embedding-output", type=Path,
                        help="Write overlap cases and source speaker IDs for policy replay.")
    args = parser.parse_args()
    worker = args.worker.resolve()
    controls = {
        "too_short": bytes(95998),
        "too_long": bytes(192002),
        "odd_length": bytes(96001),
        "silence": bytes(PCM_SIZE),
        "clipping": b"\xff\x7f" * (PCM_SIZE // 2),
    }
    control_checks = {}
    for name, pcm in controls.items():
        embedding, _, _ = inference(worker, pcm)
        control_checks[name] = (embedding is None) != (
            args.negative_control and name == "silence"
        )
    if not all(control_checks.values()):
        print(json.dumps({"status": "fail", "rejection_controls": control_checks}, indent=2))
        return 1

    vectors = []
    accepted_audio = []
    latency = []
    cpu = []
    replay = []
    for speaker, clips in audio_clips(args.test_clean):
        reader_embeddings = []
        for _, pcm in clips:
            embedding, wall_ms, cpu_ms = inference(worker, pcm)
            reader_embeddings.append(embedding)
            if embedding is not None:
                latency.append(wall_ms)
                cpu.append(cpu_ms)
        vectors.append(reader_embeddings)
        if reader_embeddings[-1] is not None:
            accepted_audio.append((speaker, clips[-1][1]))
        replay.append({"speaker": speaker, "clips": [
            {"chapter": chapter, "embedding": embedding}
            for (chapter, _), embedding in zip(clips, reader_embeddings, strict=True)
        ]})
    if len(vectors) != 40:
        raise ValueError(f"Expected all 40 test-clean readers, found {len(vectors)}")

    if args.embedding_output:
        with args.embedding_output.open("x") as output:
            json.dump(replay, output)

    overlap = {"equal_level": 0, "quieter_second_speaker": 0, "speaker_switch": 0}
    pairs = list(zip(accepted_audio[::2], accepted_audio[1::2]))
    mixed_replay = []
    for (left_id, left), (right_id, right) in pairs:
        mixed = {
            "equal_level": mix(left, right, .5, .5),
            "quieter_second_speaker": mix(left, right, .8, .2),
            "speaker_switch": left[:PCM_SIZE // 2] + right[PCM_SIZE // 2:],
        }
        for name, pcm in mixed.items():
            embedding, _, _ = inference(worker, pcm)
            overlap[name] += embedding is None
            mixed_replay.append({"scenario": name, "speakers": [left_id, right_id],
                                 "embedding": embedding})
    if args.mixed_embedding_output:
        with args.mixed_embedding_output.open("x") as output:
            json.dump(mixed_replay, output)

    genuine = []
    impostor = []
    total_pairs = {"genuine": 0, "impostor": 0}
    for index, (*_, probe) in enumerate(vectors):
        for enrolled, reader in enumerate(vectors):
            anchors = reader[:3]
            is_genuine = index == enrolled
            total_pairs["genuine" if is_genuine else "impostor"] += 1
            if probe is None or any(anchor is None for anchor in anchors):
                continue
            score = min(cosine(probe, anchor) for anchor in anchors)
            (genuine if is_genuine else impostor).append(score)
    # These are conditional pair rates for valid vectors. False rejects include
    # missing/rejected clips in the end-to-end denominator reported separately.
    rates = {}
    for threshold in (.45, .55, .65, .75, .78, .80):
        false_accepts = sum(s >= threshold for s in impostor)
        false_rejects = sum(s < threshold for s in genuine)
        rates[str(threshold)] = dict(
            false_accepts=false_accepts,
            false_rejects=false_rejects,
            conditional_far=false_accepts / len(impostor),
            conditional_frr=false_rejects / len(genuine),
            end_to_end_frr=(total_pairs["genuine"] - len(genuine) + false_rejects)
            / total_pairs["genuine"],
        )
    print(json.dumps(dict(
        status="completed", source=SOURCE, license="CC-BY-4.0", readers=len(vectors),
        clean_total=sum(map(len, vectors)), clean_accepted=len(latency),
        rejection_controls=control_checks, overlap_total_per_case=len(pairs),
        overlap_rejected=overlap, genuine_cosine=summary(genuine),
        impostor_cosine=summary(impostor), verification_rates=rates, pair_attempts=total_pairs,
        accepted_wall_ms=summary(latency), accepted_cpu_ms=summary(cpu),
        child_peak_rss_kib=resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss,
    ), indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
