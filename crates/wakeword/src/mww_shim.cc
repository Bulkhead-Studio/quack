// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Andrea Mattera
//
// microWakeWord streaming inference with TensorFlow Lite Micro, following ESPHome's
// components/micro_wake_word (preprocessor_settings.h, streaming_model.cpp).
//
// TFLM's DebugLog is provided here (build.rs leaves out tflite-micro's debug_log.cc): instead of
// printing to stderr, the text is kept in a per-thread buffer that the Rust side reads when
// construction fails, so the arena growth loop does not spam the journal.

#include "mww_shim.h"

#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <new>

#include "tensorflow/lite/experimental/microfrontend/lib/frontend.h"
#include "tensorflow/lite/experimental/microfrontend/lib/frontend_util.h"
#include "tensorflow/lite/micro/debug_log.h"
#include "tensorflow/lite/micro/micro_allocator.h"
#include "tensorflow/lite/micro/micro_interpreter.h"
#include "tensorflow/lite/micro/micro_mutable_op_resolver.h"
#include "tensorflow/lite/micro/micro_resource_variable.h"
#include "tensorflow/lite/micro/schema/schema_generated.h"

namespace {

// ESPHome preprocessor_settings.h
constexpr int kSampleRate = 16000;
constexpr int kWindowMs = 30;
constexpr float kLowerBandHz = 125.0f;
constexpr float kUpperBandHz = 7500.0f;
constexpr int kNoiseSmoothingBits = 10;
constexpr float kNoiseEvenSmoothing = 0.025f;
constexpr float kNoiseOddSmoothing = 0.06f;
constexpr float kNoiseMinSignalRemaining = 0.05f;
constexpr float kPcanStrength = 0.95f;
constexpr float kPcanOffset = 80.0f;
constexpr int kPcanGainBits = 21;
constexpr int kLogScaleShift = 6;

// ESPHome streaming_model.h: resource variables live in their own small arena of 1024 bytes on
// the 32-bit ESP32. Its bookkeeping holds pointers, so it is scaled for 64-bit targets.
constexpr size_t kVariableArenaBytes = 1024 * sizeof(void*) / 4;
constexpr int kMaxResourceVariables = 20;
constexpr size_t kAlign = 16;
constexpr size_t kLogBytes = 512;

thread_local int g_last_error = MWW_OK;
thread_local char g_log[kLogBytes];
thread_local size_t g_log_len = 0;

using OpResolver = tflite::MicroMutableOpResolver<20>;

bool register_ops(OpResolver& r) {
  // Exactly the ops ESPHome registers for streaming microWakeWord models.
  return r.AddCallOnce() == kTfLiteOk && r.AddVarHandle() == kTfLiteOk &&
         r.AddReshape() == kTfLiteOk && r.AddReadVariable() == kTfLiteOk &&
         r.AddStridedSlice() == kTfLiteOk && r.AddConcatenation() == kTfLiteOk &&
         r.AddAssignVariable() == kTfLiteOk && r.AddConv2D() == kTfLiteOk &&
         r.AddMul() == kTfLiteOk && r.AddAdd() == kTfLiteOk && r.AddMean() == kTfLiteOk &&
         r.AddFullyConnected() == kTfLiteOk && r.AddLogistic() == kTfLiteOk &&
         r.AddQuantize() == kTfLiteOk && r.AddDepthwiseConv2D() == kTfLiteOk &&
         r.AddAveragePool2D() == kTfLiteOk && r.AddMaxPool2D() == kTfLiteOk &&
         r.AddPad() == kTfLiteOk && r.AddPack() == kTfLiteOk && r.AddSplitV() == kTfLiteOk;
}

uint8_t* aligned_buffer(size_t bytes) {
  size_t rounded = (bytes + kAlign - 1) / kAlign * kAlign;
  return static_cast<uint8_t*>(std::aligned_alloc(kAlign, rounded));
}

void reset_thread_error() {
  g_last_error = MWW_OK;
  g_log_len = 0;
  g_log[0] = '\0';
}

void note(const char* text) {
  size_t room = kLogBytes - 1 - g_log_len;
  size_t n = std::strlen(text);
  if (n > room) n = room;
  std::memcpy(g_log + g_log_len, text, n);
  g_log_len += n;
  g_log[g_log_len] = '\0';
}

bool populate_frontend(FrontendState* state, int step_ms) {
  FrontendConfig cfg;
  FrontendFillConfigWithDefaults(&cfg);
  cfg.window.size_ms = kWindowMs;
  cfg.window.step_size_ms = static_cast<size_t>(step_ms);
  cfg.filterbank.num_channels = MWW_FEATURES;
  cfg.filterbank.lower_band_limit = kLowerBandHz;
  cfg.filterbank.upper_band_limit = kUpperBandHz;
  cfg.noise_reduction.smoothing_bits = kNoiseSmoothingBits;
  cfg.noise_reduction.even_smoothing = kNoiseEvenSmoothing;
  cfg.noise_reduction.odd_smoothing = kNoiseOddSmoothing;
  cfg.noise_reduction.min_signal_remaining = kNoiseMinSignalRemaining;
  cfg.pcan_gain_control.enable_pcan = 1;
  cfg.pcan_gain_control.strength = kPcanStrength;
  cfg.pcan_gain_control.offset = kPcanOffset;
  cfg.pcan_gain_control.gain_bits = kPcanGainBits;
  cfg.log_scale.enable_log = 1;
  cfg.log_scale.scale_shift = kLogScaleShift;
  return FrontendPopulateState(&cfg, state, kSampleRate) != 0;
}

}  // namespace

extern "C" void DebugLog(const char* format, va_list args) {
  if (g_log_len + 1 >= kLogBytes) return;
  int n = std::vsnprintf(g_log + g_log_len, kLogBytes - g_log_len, format, args);
  if (n > 0) {
    g_log_len += static_cast<size_t>(n);
    if (g_log_len >= kLogBytes) g_log_len = kLogBytes - 1;
  }
}

extern "C" int DebugVsnprintf(char* buffer, size_t buf_size, const char* format, va_list vlist) {
  return std::vsnprintf(buffer, buf_size, format, vlist);
}

struct MwwFrontend {
  FrontendState frontend{};
  bool frontend_ready = false;
};

struct MwwModel {
  uint8_t* model_data = nullptr;
  uint8_t* arena = nullptr;
  uint8_t* var_arena = nullptr;
  OpResolver resolver;
  tflite::MicroInterpreter* interpreter = nullptr;
  int stride = 0;
  int stride_step = 0;
};

struct MwwHandle {
  MwwFrontend* frontend = nullptr;
  MwwModel* model = nullptr;
};

extern "C" int8_t mww_scale_feature(uint16_t value) {
  // ESPHome: value = round(feature * 256 / 666) - 128, where 666 ~ 25.6 * 26.0 (the float scale
  // used in training: input = feature * 256 / (25.6 * 26.0) - 128), clamped to int8.
  constexpr int32_t kScale = 256;
  constexpr int32_t kDiv = 666;
  int32_t v = (static_cast<int32_t>(value) * kScale + kDiv / 2) / kDiv - 128;
  if (v < -128) v = -128;
  if (v > 127) v = 127;
  return static_cast<int8_t>(v);
}

extern "C" int mww_last_error(void) { return g_last_error; }

extern "C" const char* mww_last_message(void) { return g_log; }

extern "C" void mww_frontend_free(MwwFrontend* f) {
  if (f == nullptr) return;
  if (f->frontend_ready) FrontendFreeStateContents(&f->frontend);
  delete f;
}

extern "C" MwwFrontend* mww_frontend_new(int step_ms) {
  reset_thread_error();
  if (step_ms <= 0) {
    g_last_error = MWW_ERR_FRONTEND;
    note("invalid step_ms");
    return nullptr;
  }
  auto* f = new (std::nothrow) MwwFrontend();
  if (f == nullptr) {
    g_last_error = MWW_ERR_MEMORY;
    return nullptr;
  }
  if (!populate_frontend(&f->frontend, step_ms)) {
    g_last_error = MWW_ERR_FRONTEND;
    note("FrontendPopulateState failed");
    mww_frontend_free(f);
    return nullptr;
  }
  f->frontend_ready = true;
  return f;
}

extern "C" void mww_frontend_reset(MwwFrontend* f) {
  if (f == nullptr || !f->frontend_ready) return;
  FrontendReset(&f->frontend);
}

extern "C" int mww_frontend_process(MwwFrontend* f, const int16_t* samples, size_t n,
                                    size_t* consumed, int8_t* out_features) {
  *consumed = 0;
  while (*consumed < n) {
    size_t read = 0;
    FrontendOutput fo =
        FrontendProcessSamples(&f->frontend, samples + *consumed, n - *consumed, &read);
    *consumed += read;
    if (fo.size == 0) {
      if (read == 0) break;
      continue;
    }
    if (fo.size != MWW_FEATURES) return -1;
    for (int i = 0; i < MWW_FEATURES; ++i) {
      out_features[i] = mww_scale_feature(fo.values[i]);
    }
    return 1;
  }
  return 0;
}

extern "C" void mww_model_free(MwwModel* m) {
  if (m == nullptr) return;
  if (m->interpreter != nullptr) m->interpreter->~MicroInterpreter();
  std::free(m->interpreter);
  std::free(m->model_data);
  std::free(m->arena);
  std::free(m->var_arena);
  delete m;
}

static MwwModel* fail_model(MwwModel* m, int code, const char* why) {
  g_last_error = code;
  note(why);
  mww_model_free(m);
  return nullptr;
}

extern "C" MwwModel* mww_model_new(const uint8_t* model, size_t len, size_t arena_bytes) {
  reset_thread_error();
  if (model == nullptr || len < 8) {
    g_last_error = MWW_ERR_MODEL;
    note("invalid arguments");
    return nullptr;
  }
  auto* m = new (std::nothrow) MwwModel();
  if (m == nullptr) {
    g_last_error = MWW_ERR_MEMORY;
    return nullptr;
  }
  m->model_data = aligned_buffer(len);
  m->arena = aligned_buffer(arena_bytes);
  m->var_arena = aligned_buffer(kVariableArenaBytes);
  if (m->model_data == nullptr || m->arena == nullptr || m->var_arena == nullptr) {
    return fail_model(m, MWW_ERR_MEMORY, "out of memory");
  }
  std::memcpy(m->model_data, model, len);

  flatbuffers::Verifier verifier(m->model_data, len);
  if (!tflite::VerifyModelBuffer(verifier)) {
    return fail_model(m, MWW_ERR_MODEL, "not a valid TFLite flatbuffer");
  }
  const tflite::Model* flat = tflite::GetModel(m->model_data);
  if (flat->version() != TFLITE_SCHEMA_VERSION) {
    return fail_model(m, MWW_ERR_MODEL, "unsupported TFLite schema version");
  }
  if (!register_ops(m->resolver)) {
    return fail_model(m, MWW_ERR_OPS, "cannot register ops");
  }
  tflite::MicroAllocator* var_alloc =
      tflite::MicroAllocator::Create(m->var_arena, kVariableArenaBytes);
  tflite::MicroResourceVariables* vars =
      var_alloc ? tflite::MicroResourceVariables::Create(var_alloc, kMaxResourceVariables)
                : nullptr;
  if (vars == nullptr) {
    return fail_model(m, MWW_ERR_OPS, "cannot create resource variables");
  }
  // Placement new: MicroInterpreter has no virtual delete in TFLM builds.
  void* mem = std::aligned_alloc(
      alignof(tflite::MicroInterpreter),
      (sizeof(tflite::MicroInterpreter) + kAlign - 1) / kAlign * kAlign);
  if (mem == nullptr) {
    return fail_model(m, MWW_ERR_MEMORY, "out of memory");
  }
  m->interpreter =
      new (mem) tflite::MicroInterpreter(flat, m->resolver, m->arena, arena_bytes, vars);
  if (m->interpreter->AllocateTensors() != kTfLiteOk) {
    return fail_model(m, MWW_ERR_ARENA, "AllocateTensors failed");
  }
  if (m->interpreter->inputs_size() != 1 || m->interpreter->outputs_size() != 1) {
    return fail_model(m, MWW_ERR_MODEL, "the model needs exactly one input and one output");
  }
  TfLiteTensor* in = m->interpreter->input(0);
  TfLiteTensor* out = m->interpreter->output(0);
  if (in == nullptr || out == nullptr || in->dims->size != 3 || in->dims->data[0] != 1 ||
      in->dims->data[1] < 1 || in->dims->data[2] != MWW_FEATURES || in->type != kTfLiteInt8 ||
      out->type != kTfLiteUInt8) {
    return fail_model(m, MWW_ERR_MODEL, "unexpected model input/output shape or type");
  }
  m->stride = in->dims->data[1];
  return m;
}

extern "C" int mww_model_push_slice(MwwModel* m, const int8_t* features, uint8_t* prob) {
  TfLiteTensor* in = m->interpreter->input(0);
  m->stride_step %= m->stride;
  int8_t* dst = in->data.int8 + MWW_FEATURES * m->stride_step;
  std::memcpy(dst, features, MWW_FEATURES);
  ++m->stride_step;
  if (m->stride_step >= m->stride) {
    if (m->interpreter->Invoke() != kTfLiteOk) return -1;
    *prob = m->interpreter->output(0)->data.uint8[0];
    return 1;
  }
  return 0;
}

extern "C" int mww_model_reset(MwwModel* m) {
  m->stride_step = 0;
  TfLiteTensor* in = m->interpreter->input(0);
  std::memset(in->data.int8, 0, in->bytes);
  return m->interpreter->Reset() == kTfLiteOk ? 0 : -1;
}

extern "C" size_t mww_model_arena_used(const MwwModel* m) {
  return m->interpreter->arena_used_bytes();
}

extern "C" int mww_model_stride(const MwwModel* m) { return m->stride; }

// ---- Legacy single-model handle (wraps MwwFrontend + MwwModel cleanly) ----

extern "C" void mww_free(MwwHandle* h) {
  if (h == nullptr) return;
  mww_model_free(h->model);
  mww_frontend_free(h->frontend);
  delete h;
}

extern "C" MwwHandle* mww_new(const uint8_t* model, size_t len, size_t arena_bytes, int step_ms) {
  if (model == nullptr || len < 8 || step_ms <= 0) {
    reset_thread_error();
    g_last_error = MWW_ERR_MODEL;
    note("invalid arguments");
    return nullptr;
  }
  MwwModel* m = mww_model_new(model, len, arena_bytes);
  if (m == nullptr) return nullptr;
  MwwFrontend* f = mww_frontend_new(step_ms);
  if (f == nullptr) {
    mww_model_free(m);
    return nullptr;
  }
  auto* h = new (std::nothrow) MwwHandle();
  if (h == nullptr) {
    mww_model_free(m);
    mww_frontend_free(f);
    g_last_error = MWW_ERR_MEMORY;
    return nullptr;
  }
  h->frontend = f;
  h->model = m;
  return h;
}

extern "C" int mww_reset(MwwHandle* h) {
  mww_frontend_reset(h->frontend);
  return mww_model_reset(h->model);
}

extern "C" int mww_soft_reset(MwwHandle* h) {
  return mww_model_reset(h->model);
}

extern "C" int mww_process(MwwHandle* h, const int16_t* samples, size_t n, size_t* consumed,
                           uint8_t* prob) {
  *consumed = 0;
  int8_t slice[MWW_FEATURES];
  while (*consumed < n) {
    size_t step_consumed = 0;
    int frc = mww_frontend_process(h->frontend, samples + *consumed, n - *consumed, &step_consumed,
                                   slice);
    *consumed += step_consumed;
    if (frc < 0) return -1;
    if (frc == 0) break;
    int mrc = mww_model_push_slice(h->model, slice, prob);
    if (mrc != 0) return mrc;
  }
  return 0;
}

extern "C" size_t mww_arena_used(const MwwHandle* h) { return mww_model_arena_used(h->model); }

extern "C" int mww_stride(const MwwHandle* h) { return mww_model_stride(h->model); }
