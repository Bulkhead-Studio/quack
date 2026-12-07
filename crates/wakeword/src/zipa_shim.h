// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
//
// Zero-link-dependency C11 runtime loader for ONNX Runtime (`libonnxruntime.so`) driving
// open-vocabulary IPA CTC inference (`ZIPA`). Uses POSIX `dlopen` + ABI-frozen ORT C API vtable
// slots (indices 0..=100, unchanged since ORT v1.1 through v1.28.2+).

#ifndef QUACK_WAKEWORD_ZIPA_SHIM_H_
#define QUACK_WAKEWORD_ZIPA_SHIM_H_

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct ZipaSession ZipaSession;

// Loads `libonnxruntime` dynamically (trying `ort_lib_path` if non-empty, then standard Quack
// locations) and opens the ZIPA CTC ONNX model at `model_path` using `intra_threads` CPU threads.
// Returns NULL on error; read detail with `zipa_last_error()`.
ZipaSession* zipa_session_new(const char* model_path, const char* ort_lib_path, int intra_threads);

// Runs one `[1, num_frames, 80]` float32 Kaldi fbank window through ZIPA and writes
// `[out_frames, out_vocab]` float32 log-probabilities into `out_log_probs` (capacity
// `out_capacity` floats). Returns 0 on success, -1 on error.
int zipa_session_run(ZipaSession* sess, const float* feats, int64_t num_frames,
                     float* out_log_probs, size_t out_capacity, size_t* out_frames,
                     size_t* out_vocab);

// Runs one `[1, 80, num_frames]` float32 Whisper Slaney log-mel window (`num_frames` even,
// 2..=3000) through `tiny-encoder.int8.onnx` requesting only `n_layer_cross_v` (`[L>=2, 1, Te, D]`),
// and writes the concatenated top-2 layers (`[cv[L-1, 0], cv[L-2, 0]]`) per frame into
// `out_hidden` as row-major `[out_frames, out_dims]` (`[Te, 2*D]`, 768 dims for Whisper-tiny).
// Returns 0 on success, -1 on error.
int whisper_enc_session_run(ZipaSession* sess, const float* mel, int64_t num_frames,
                            float* out_hidden, size_t out_capacity, size_t* out_frames,
                            size_t* out_dims);

// Returns the last thread-local error message (NUL-terminated).
const char* zipa_last_error(void);

// Releases the ONNX Runtime session (the loaded shared library stays resident for process safety).
void zipa_session_free(ZipaSession* sess);

#ifdef __cplusplus
}  // extern "C"
#endif

#endif  // QUACK_WAKEWORD_ZIPA_SHIM_H_
