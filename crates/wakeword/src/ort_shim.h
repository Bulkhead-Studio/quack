// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
//
// Zero-link-dependency C11 runtime loader for ONNX Runtime (`libonnxruntime.so`) driving
// WhisperWake encoder inference (`tiny-encoder.int8.onnx`). Uses POSIX `dlopen` + ABI-frozen
// ORT C API vtable slots (indices 0..=100, unchanged since ORT v1.1 through v1.28.2+).

#ifndef QUACK_WAKEWORD_ORT_SHIM_H_
#define QUACK_WAKEWORD_ORT_SHIM_H_

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct QuackOrtSession QuackOrtSession;
typedef struct QuackSpeechModel QuackSpeechModel;

// Loads `libonnxruntime` dynamically (trying `ort_lib_path` if non-empty, then standard Quack
// locations) and opens the ONNX model at `model_path` using `intra_threads` CPU threads.
// Returns NULL on error; read detail with `ort_last_error()`.
QuackOrtSession* ort_session_new(const char* model_path, const char* ort_lib_path,
                                 int intra_threads);

// Runs one `[1, 80, num_frames]` float32 Whisper Slaney log-mel window (`num_frames` even,
// 2..=3000) through `tiny-encoder.int8.onnx` requesting only `n_layer_cross_v` (`[L>=2, 1, Te, D]`),
// and writes the concatenated top-2 layers (`[cv[L-1, 0], cv[L-2, 0]]`) per frame into
// `out_hidden` as row-major `[out_frames, out_dims]` (`[Te, 2*D]`, 768 dims for Whisper-tiny).
// Returns 0 on success, -1 on error.
int whisper_enc_session_run(QuackOrtSession* sess, const float* mel, int64_t num_frames,
                            float* out_hidden, size_t out_capacity, size_t* out_frames,
                            size_t* out_dims);

// Returns the last thread-local error message (NUL-terminated).
const char* ort_last_error(void);

// Releases the ONNX Runtime session (the loaded shared library stays resident for process safety).
void ort_session_free(QuackOrtSession* sess);

// One stateful Silero VAD stream. All tensor buffers have fixed sizes and stay
// owned by the stream. Each call consumes exactly 32 ms at 16 kHz mono.
QuackSpeechModel* speech_model_new(const uint8_t* bytes, size_t len, const char* ort_lib_path);
int speech_model_predict(QuackSpeechModel* model, const int16_t* frame, float* probability);
void speech_model_reset(QuackSpeechModel* model);
void speech_model_free(QuackSpeechModel* model);

#ifdef __cplusplus
}  // extern "C"
#endif

#endif  // QUACK_WAKEWORD_ORT_SHIM_H_
