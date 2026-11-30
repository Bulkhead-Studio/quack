// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
#define _POSIX_C_SOURCE 200809L
#include <errno.h>
#include <math.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/prctl.h>
#include <unistd.h>

#include "c-api.h"
#include "onnxruntime_c_api.h"

enum {
    SAMPLE_RATE = 16000,
    MIN_SAMPLES = 5 * SAMPLE_RATE / 2,
    MAX_SAMPLES = 6 * SAMPLE_RATE,
    MAX_HALF_WINDOW = 2 * SAMPLE_RATE,
    WORKER_THREADS = 2,
    FRAME_STRIDE = 270,
    FRAME_SIZE = 991,
    LEVEL_WINDOW = SAMPLE_RATE / 10,
    CLASSES = 7,
    DIMENSIONS = 192,
    BACKEND_FAILURE = 1,
    INPUT_REJECTED = 2,
};

static uint8_t pcm[2 * MAX_SAMPLES + 1];
static float samples[MAX_SAMPLES];
static float segment_samples[MAX_SAMPLES];

static void wipe(void *memory, size_t bytes) {
    volatile unsigned char *data = memory;
    while (bytes--) {
        *data++ = 0;
    }
}

static int read_pcm(void) {
    size_t bytes = 0;
    while (bytes < sizeof(pcm)) {
        ssize_t n = read(STDIN_FILENO, pcm + bytes, sizeof(pcm) - bytes);
        if (n < 0) {
            if (errno == EINTR) {
                continue;
            }
            return 0;
        }
        if (n == 0) {
            break;
        }
        bytes += (size_t)n;
    }
    if (bytes % 2 || bytes < 2 * MIN_SAMPLES || bytes > 2 * MAX_SAMPLES) {
        return 0;
    }
    int clipped = 0;
    int count = (int)bytes / 2;
    for (int i = 0; i < count; ++i) {
        int32_t value = pcm[2 * i] + 256 * pcm[2 * i + 1];
        if (value >= 32768) {
            value -= 65536;
        }
        samples[i] = value / 32768.0f;
        clipped += value <= -32760 || value >= 32760;
    }
    return clipped * 100 <= count ? count : 0;
}

// Segmentation 3.0 powerset classes: silence, speakers 1–3, and their
// three possible pairs. Limit the analysis to frames inside the signal.
static int single_voice(const float *log_prob, int count) {
    int singles[3] = {0};
    int overlap = 0;
    int overlap_run = 0;
    int weak_overlap_run = 0;
    const int total_frames = (count - FRAME_SIZE) / FRAME_STRIDE + 1;
    for (int frame = 0; frame < total_frames; ++frame) {
        const float *row = log_prob + frame * CLASSES;
        int best = 0;
        for (int c = 0; c < CLASSES; ++c) {
            if (!isfinite(row[c])) {
                return BACKEND_FAILURE;
            }
            if (row[c] > row[best]) {
                best = c;
            }
        }
        // Reject sustained overlap including ambiguous two-voice frames.
        float pair_prob = expf(row[4]) + expf(row[5]) + expf(row[6]);
        int possible_overlap = best >= 4 || pair_prob >= 0.35f;
        overlap += possible_overlap;
        overlap_run = possible_overlap ? overlap_run + 1 : 0;
        // A sustained weak posterior can expose a quieter background
        // voice even while the loud primary wins every frame.
        weak_overlap_run = pair_prob >= 0.016f ? weak_overlap_run + 1 : 0;
        if (overlap_run >= 5 || overlap >= 12 || weak_overlap_run >= 10) {
            return INPUT_REJECTED;
        }
        if (best >= 1 && best <= 3) {
            singles[best - 1]++;
        }
    }
    int primary = 0;
    for (int i = 1; i < 3; ++i) {
        if (singles[i] > singles[primary]) {
            primary = i;
        }
    }
    int other = singles[0] + singles[1] + singles[2] - singles[primary];
    int min_single = (total_frames * 45) / 100;
    if (min_single < 55) {
        min_single = 55;
    } else if (min_single > 90) {
        min_single = 90;
    }
    return singles[primary] >= min_single && other <= 10 ? 0 : INPUT_REJECTED;
}

// Make quiet speech in pauses more visible to the segmenter. Keep the
// embedding on the original PCM and cap gain so it does not amplify silence.
static void normalize_segments(int count) {
    for (int i = 0; i < count; i += LEVEL_WINDOW) {
        const int end = i + LEVEL_WINDOW < count ? i + LEVEL_WINDOW : count;
        double energy = 0;
        for (int j = i; j < end; ++j) {
            energy += samples[j] * samples[j];
        }
        const double rms = sqrt(energy / (end - i));
        const double gain = fmin(8, 0.08 / fmax(0.002, rms));
        for (int j = i; j < end; ++j) {
            segment_samples[j] = fmaxf(-1, fminf(1, samples[j] * gain));
        }
    }
}

static int quieter_overlap(const float *log_prob, int frames) {
    int consecutive = 0;
    for (int frame = 0; frame < frames; ++frame) {
        const float *row = log_prob + frame * CLASSES;
        const float pair_prob = expf(row[4]) + expf(row[5]) + expf(row[6]);
        if (!isfinite(pair_prob)) {
            return BACKEND_FAILURE;
        }
        consecutive = pair_prob >= 0.064f ? consecutive + 1 : 0;
        if (consecutive >= 6) {
            return INPUT_REJECTED;
        }
    }
    return 0;
}

static int load_segmentation(const OrtApi *ort, const char *model,
                             OrtEnv **env, OrtSession **session) {
    OrtSessionOptions *options = NULL;
    OrtStatus *error = NULL;
    int ok = 0;

#define ORT(call) do { error = ort->call; if (error) goto done; } while (0)
    ORT(CreateEnv(ORT_LOGGING_LEVEL_ERROR, "quack-speaker", env));
    ORT(CreateSessionOptions(&options));
    ORT(SetIntraOpNumThreads(options, WORKER_THREADS));
    ORT(SetInterOpNumThreads(options, 1));
    ORT(DisableCpuMemArena(options));
    ORT(DisableMemPattern(options));
    ORT(CreateSession(*env, model, options, session));
    ok = 1;

done:
    if (error) {
        ort->ReleaseStatus(error);
    }
    if (options) {
        ort->ReleaseSessionOptions(options);
    }
    if (!ok) {
        if (*session) {
            ort->ReleaseSession(*session);
            *session = NULL;
        }
        if (*env) {
            ort->ReleaseEnv(*env);
            *env = NULL;
        }
    }
    return ok;
#undef ORT
}

static int segmentation(const OrtApi *ort, OrtSession *session, int count) {
    OrtMemoryInfo *memory = NULL;
    OrtValue *input = NULL;
    OrtValue *output = NULL;
    OrtTensorTypeAndShapeInfo *shape_info = NULL;
    OrtStatus *error = NULL;
    int result = BACKEND_FAILURE;

#define ORT(call) do { error = ort->call; if (error) goto done; } while (0)
    ORT(CreateCpuMemoryInfo(OrtArenaAllocator, OrtMemTypeDefault, &memory));
    const int64_t shape[] = {1, 1, count};
    const size_t bytes = (size_t)count * sizeof(float);
    memcpy(segment_samples, samples, bytes);
    ORT(CreateTensorWithDataAsOrtValue(memory, segment_samples, bytes,
        shape, 3, ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT, &input));
    const char *inputs[] = {"x"};
    const char *outputs[] = {"y"};
    const OrtValue *input_values[] = {input};
    const int frames = (count - FRAME_SIZE) / FRAME_STRIDE + 1;
    for (int pass = 0; pass < 2; ++pass) {
        result = BACKEND_FAILURE;
        if (pass) {
            normalize_segments(count);
        }
        ORT(Run(session, NULL, inputs, input_values, 1, outputs, 1, &output));
        ORT(GetTensorTypeAndShape(output, &shape_info));
        size_t rank = 0;
        ORT(GetDimensionsCount(shape_info, &rank));
        if (rank != 3) {
            goto done;
        }
        int64_t dimensions[3];
        ORT(GetDimensions(shape_info, dimensions, 3));
        ONNXTensorElementDataType type;
        ORT(GetTensorElementType(shape_info, &type));
        if (type != ONNX_TENSOR_ELEMENT_DATA_TYPE_FLOAT ||
            dimensions[0] != 1 || dimensions[1] != frames || dimensions[2] != CLASSES) {
            goto done;
        }
        void *values = NULL;
        ORT(GetTensorMutableData(output, &values));
        result = pass ? quieter_overlap(values, frames) : single_voice(values, count);
        ort->ReleaseTensorTypeAndShapeInfo(shape_info);
        ort->ReleaseValue(output);
        shape_info = NULL;
        output = NULL;
        if (result) {
            break;
        }
    }

done:
    if (error) {
        ort->ReleaseStatus(error);
    }
    if (shape_info) {
        ort->ReleaseTensorTypeAndShapeInfo(shape_info);
    }
    if (output) {
        ort->ReleaseValue(output);
    }
    if (input) {
        ort->ReleaseValue(input);
    }
    if (memory) {
        ort->ReleaseMemoryInfo(memory);
    }
    return result;
#undef ORT
}

static int embed(const SherpaOnnxSpeakerEmbeddingExtractor *extractor,
                 const float *audio, int count, float *embedding) {
    const SherpaOnnxOnlineStream *stream =
        SherpaOnnxSpeakerEmbeddingExtractorCreateStream(extractor);
    if (!stream) {
        return BACKEND_FAILURE;
    }
    const float *raw = NULL;
    int result = BACKEND_FAILURE;
    SherpaOnnxOnlineStreamAcceptWaveform(stream, SAMPLE_RATE, audio, count);
    SherpaOnnxOnlineStreamInputFinished(stream);
    if (!SherpaOnnxSpeakerEmbeddingExtractorIsReady(extractor, stream)) {
        goto done;
    }
    raw = SherpaOnnxSpeakerEmbeddingExtractorComputeEmbedding(extractor, stream);
    if (!raw) {
        goto done;
    }
    double norm2 = 0;
    for (int i = 0; i < DIMENSIONS; ++i) {
        norm2 += (double)raw[i] * raw[i];
    }
    if (!isfinite(norm2) || norm2 <= 0) {
        goto done;
    }
    double norm = sqrt(norm2);
    for (int i = 0; i < DIMENSIONS; ++i) {
        embedding[i] = (float)(raw[i] / norm);
    }
    result = 0;

done:
    if (raw) {
        SherpaOnnxSpeakerEmbeddingExtractorDestroyEmbedding(raw);
    }
    SherpaOnnxDestroyOnlineStream(stream);
    return result;
}

static int extract(const SherpaOnnxSpeakerEmbeddingExtractor *extractor,
                   int count, float *embedding) {
    int result = BACKEND_FAILURE;
    float first[DIMENSIONS] = {0};
    float last[DIMENSIONS] = {0};
    if (SherpaOnnxSpeakerEmbeddingExtractorDim(extractor) != DIMENSIONS) {
        goto done;
    }
    // A diarizer can assign the same segment label to successive voices.
    // After full-utterance segmentation confirms single speech, bound each
    // half to 2.0 s at the clip's start and end so 6 s turns stay constant
    // time, require half agreement, and emit their normalized mean.
    const int half = count / 2;
    const int window = half < MAX_HALF_WINDOW ? half : MAX_HALF_WINDOW;
    result = embed(extractor, samples, window, first);
    if (result) {
        goto done;
    }
    result = embed(extractor, samples + (count - window), window, last);
    if (result) {
        goto done;
    }
    double similarity = 0;
    double norm2 = 0;
    for (int i = 0; i < DIMENSIONS; ++i) {
        similarity += (double)first[i] * last[i];
        double sum = (double)first[i] + (double)last[i];
        norm2 += sum * sum;
    }
    if (!isfinite(similarity)) {
        result = BACKEND_FAILURE;
        goto done;
    }
    if (similarity < 0.40) {
        result = INPUT_REJECTED;
        goto done;
    }
    if (!isfinite(norm2) || norm2 <= 0) {
        result = BACKEND_FAILURE;
        goto done;
    }
    double norm = sqrt(norm2);
    for (int i = 0; i < DIMENSIONS; ++i) {
        embedding[i] = (float)(((double)first[i] + (double)last[i]) / norm);
    }
    result = 0;

done:
    wipe(first, sizeof(first));
    wipe(last, sizeof(last));
    return result;
}

int main(int argc, char **argv) {
    (void)argv;
    if (argc != 1) {
        return INPUT_REJECTED;
    }
    // PCM and embeddings must stay out of crash dumps.
    if (prctl(PR_SET_DUMPABLE, 0L, 0L, 0L, 0L) < 0) {
        return BACKEND_FAILURE;
    }
    if (signal(SIGPIPE, SIG_IGN) == SIG_ERR) {
        return BACKEND_FAILURE;
    }
    const OrtApi *ort = OrtGetApiBase()->GetApi(ORT_API_VERSION);
    if (!ort) {
        return BACKEND_FAILURE;
    }
    char path[4096];
    ssize_t length = readlink("/proc/self/exe", path, sizeof(path) - 1);
    if (length < 0 || (size_t)length >= sizeof(path) - 1) {
        return BACKEND_FAILURE;
    }
    path[length] = '\0';
    char *base = strrchr(path, '/');
    if (!base || (size_t)(base - path) + sizeof("/segmentation.onnx") > sizeof(path)) {
        return BACKEND_FAILURE;
    }

    OrtEnv *env = NULL;
    OrtSession *seg_session = NULL;
    const SherpaOnnxSpeakerEmbeddingExtractor *extractor = NULL;
    float embedding[DIMENSIONS] = {0};
    int result = BACKEND_FAILURE;

    // Preload both models before reading stdin so callers can spawn at speech
    // onset and pay only inference latency after end-of-speech.
    strcpy(base + 1, "segmentation.onnx");
    if (!load_segmentation(ort, path, &env, &seg_session)) {
        goto done;
    }
    strcpy(base + 1, "campplus.onnx");
    SherpaOnnxSpeakerEmbeddingExtractorConfig config = {
        .model = path,
        .num_threads = WORKER_THREADS,
        .provider = "cpu",
    };
    extractor = SherpaOnnxCreateSpeakerEmbeddingExtractor(&config);
    if (!extractor || SherpaOnnxSpeakerEmbeddingExtractorDim(extractor) != DIMENSIONS) {
        goto done;
    }
    fputs("ready\n", stderr);
    fflush(stderr);

    int count = read_pcm();
    if (!count) {
        result = INPUT_REJECTED;
        goto done;
    }
    result = segmentation(ort, seg_session, count);
    ort->ReleaseSession(seg_session);
    seg_session = NULL;
    if (result) {
        goto done;
    }
    result = extract(extractor, count, embedding);
    if (result) {
        goto done;
    }
    printf("{\"model\":\"3dspeaker-campplus-zh-en-v1\",\"embedding\":[");
    for (int i = 0; i < DIMENSIONS; ++i) {
        printf(i ? ",%.9g" : "%.9g", embedding[i]);
    }
    puts("]}");
    if (fflush(stdout) == EOF) {
        result = BACKEND_FAILURE;
    }

done:
    wipe(pcm, sizeof(pcm));
    wipe(samples, sizeof(samples));
    wipe(segment_samples, sizeof(segment_samples));
    wipe(embedding, sizeof(embedding));
    if (extractor) {
        SherpaOnnxDestroySpeakerEmbeddingExtractor(extractor);
    }
    if (seg_session) {
        ort->ReleaseSession(seg_session);
    }
    if (env) {
        ort->ReleaseEnv(env);
    }
    return result;
}
