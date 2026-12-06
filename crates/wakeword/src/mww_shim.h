// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
//
// C ABI around TensorFlow Lite Micro and the microfrontend, shaped like ESPHome's micro_wake_word:
// audio in, one uint8 probability out per model invocation. Supports both single-model handles
// (`MwwHandle`) and shared-frontend multi-model streaming (`MwwFrontend` + `MwwModel`).

#ifndef HOME_COMPANION_WAKEWORD_MWW_SHIM_H_
#define HOME_COMPANION_WAKEWORD_MWW_SHIM_H_

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define MWW_FEATURES 40

// Reasons recorded by mww_new / mww_frontend_new / mww_model_new when returning NULL.
#define MWW_OK 0
#define MWW_ERR_MODEL 1     // not a TFLite flatbuffer, wrong schema version, unexpected input/output
#define MWW_ERR_OPS 2       // op resolver or resource variables could not be set up
#define MWW_ERR_ARENA 3     // AllocateTensors failed: the tensor arena is too small
#define MWW_ERR_FRONTEND 4  // the microfrontend could not be initialised
#define MWW_ERR_MEMORY 5    // out of memory

typedef struct MwwHandle MwwHandle;
typedef struct MwwFrontend MwwFrontend;
typedef struct MwwModel MwwModel;

// Builds the interpreter and the audio front end. The model bytes are copied.
// step_ms is the manifest's feature_step_size. Returns NULL on error: the reason is then given by
// mww_last_error() and the TFLM log text by mww_last_message(), both on the calling thread.
MwwHandle* mww_new(const uint8_t* model, size_t len, size_t arena_bytes, int step_ms);

// Reason of the last failure on this thread (MWW_OK after a success).
int mww_last_error(void);

// TFLM's log output captured on this thread since the last constructor (NUL-terminated, truncated).
const char* mww_last_message(void);

// Feeds up to n samples (16 kHz mono). Stops after the first new probability so the caller sees
// every one: *consumed tells how many samples were used. Returns 1 when *prob is new, 0 when all
// samples were consumed without a new probability, -1 on error.
int mww_process(MwwHandle* h, const int16_t* samples, size_t n, size_t* consumed, uint8_t* prob);

// Back to the state right after mww_new: front end, model input, variable tensors and resource
// variables (the streaming state). Returns 0 on success, -1 on error.
int mww_reset(MwwHandle* h);

// Resets only the model input, variable tensors and resource variables while preserving the
// microfrontend's converged PCAN noise-floor estimator across conversation turn boundaries.
int mww_soft_reset(MwwHandle* h);

// Bytes of the tensor arena actually used after AllocateTensors.
size_t mww_arena_used(const MwwHandle* h);

// Model input stride (feature slices per invocation).
int mww_stride(const MwwHandle* h);

void mww_free(MwwHandle* h);

// ---- Shared-frontend multi-model API (one FrontendState feeding 1..=N MwwModel instances) ----

// Builds a standalone ESPHome microfrontend for 16 kHz mono audio at `step_ms` (typically 10 ms).
MwwFrontend* mww_frontend_new(int step_ms);

// Feeds up to n samples. Stops after the first quantized slice (`MWW_FEATURES` int8 values written
// to `out_features`). Returns 1 on new slice, 0 when all samples consumed with no new slice, -1 error.
int mww_frontend_process(MwwFrontend* f, const int16_t* samples, size_t n, size_t* consumed,
                         int8_t* out_features);

void mww_frontend_reset(MwwFrontend* f);
void mww_frontend_free(MwwFrontend* f);

// Builds a standalone TFLite Micro streaming model interpreter without its own frontend.
MwwModel* mww_model_new(const uint8_t* model, size_t len, size_t arena_bytes);

// Appends one quantized slice (`MWW_FEATURES` int8 values). Invokes once `stride` slices arrive.
// Returns 1 when `*prob` is new, 0 while accumulating stride, -1 on error.
int mww_model_push_slice(MwwModel* m, const int8_t* features, uint8_t* prob);

int mww_model_reset(MwwModel* m);
size_t mww_model_arena_used(const MwwModel* m);
int mww_model_stride(const MwwModel* m);
void mww_model_free(MwwModel* m);

// ESPHome's quantization of one front-end value to the model's int8 input.
int8_t mww_scale_feature(uint16_t value);

#ifdef __cplusplus
}  // extern "C"
#endif

#endif  // HOME_COMPANION_WAKEWORD_MWW_SHIM_H_
