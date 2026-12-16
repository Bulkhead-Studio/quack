// SPDX-License-Identifier: GPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Guy Dahan
//
// Minimal POSIX `dlopen` shim for ONNX Runtime C API (`OrtGetApiBase()->GetApi(17)`), verified
// against `onnxruntime_c_api.h` v1.28.2 via `offsetof(OrtApi, ...)`. All 22 required function
// slots lie in ORT API v1 indices 0..=100 (ABI-frozen across ORT 1.1..1.28.2+), plus optional
// slot 130 (`AddSessionConfigEntry`, ORT API v17+) used to disable idle thread-pool spinning.

#define _POSIX_C_SOURCE 200809L

#include "ort_shim.h"

#include <dlfcn.h>
#include <pthread.h>
#include <stdarg.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct OrtEnv OrtEnv;
typedef struct OrtStatus OrtStatus;
typedef struct OrtMemoryInfo OrtMemoryInfo;
typedef struct OrtSession OrtSession;
typedef struct OrtValue OrtValue;
typedef struct OrtRunOptions OrtRunOptions;
typedef struct OrtTensorTypeAndShapeInfo OrtTensorTypeAndShapeInfo;
typedef struct OrtSessionOptions OrtSessionOptions;

typedef struct OrtApiBase {
  const void* (*GetApi)(uint32_t version);
  const char* (*GetVersionString)(void);
} OrtApiBase;

typedef const OrtApiBase* (*OrtGetApiBaseFn)(void);

// Verified ORT C API vtable slot indices (exact `offsetof(OrtApi, field) / sizeof(void*)`).
enum {
  SLOT_GET_ERROR_MESSAGE = 2,
  SLOT_CREATE_ENV = 3,
  SLOT_CREATE_SESSION = 7,
  SLOT_CREATE_SESSION_FROM_ARRAY = 8,
  SLOT_RUN = 9,
  SLOT_CREATE_SESSION_OPTIONS = 10,
  SLOT_SET_GRAPH_OPT_LEVEL = 23,
  SLOT_SET_INTRA_OP_THREADS = 24,
  SLOT_SET_INTER_OP_THREADS = 25,
  SLOT_CREATE_TENSOR_WITH_DATA = 49,
  SLOT_GET_TENSOR_MUTABLE_DATA = 51,
  SLOT_GET_TENSOR_ELEMENT_TYPE = 60,
  SLOT_GET_DIMENSIONS_COUNT = 61,
  SLOT_GET_DIMENSIONS = 62,
  SLOT_GET_TENSOR_TYPE_AND_SHAPE = 65,
  SLOT_CREATE_CPU_MEMORY_INFO = 69,
  SLOT_RELEASE_ENV = 92,
  SLOT_RELEASE_STATUS = 93,
  SLOT_RELEASE_MEMORY_INFO = 94,
  SLOT_RELEASE_SESSION = 95,
  SLOT_RELEASE_VALUE = 96,
  SLOT_RELEASE_TENSOR_TYPE_AND_SHAPE_INFO = 99,
  SLOT_RELEASE_SESSION_OPTIONS = 100,
  // ORT API v17+ optional slot (verified via offsetof(OrtApi, AddSessionConfigEntry) / sizeof(void*)).
  SLOT_ADD_SESSION_CONFIG_ENTRY = 130,
};

enum {
  QUACK_ORT_LOG_WARNING = 2,
  QUACK_ORT_ENABLE_ALL = 99,
  QUACK_ORT_ARENA_ALLOCATOR = 1,
  QUACK_ORT_MEM_TYPE_DEFAULT = 0,
  QUACK_ONNX_TENSOR_FLOAT = 1,
  QUACK_ONNX_TENSOR_INT64 = 7,
};

typedef const char* (*FnGetErrorMessage)(const OrtStatus*);
typedef OrtStatus* (*FnCreateEnv)(int, const char*, OrtEnv**);
typedef OrtStatus* (*FnCreateSession)(const OrtEnv*, const char*, const OrtSessionOptions*,
                                      OrtSession**);
typedef OrtStatus* (*FnCreateSessionFromArray)(const OrtEnv*, const void*, size_t,
                                             const OrtSessionOptions*, OrtSession**);
typedef OrtStatus* (*FnRun)(OrtSession*, const OrtRunOptions*, const char* const*,
                            const OrtValue* const*, size_t, const char* const*, size_t, OrtValue**);
typedef OrtStatus* (*FnCreateSessionOptions)(OrtSessionOptions**);
typedef OrtStatus* (*FnSetGraphOptLevel)(OrtSessionOptions*, int);
typedef OrtStatus* (*FnSetIntraOpThreads)(OrtSessionOptions*, int);
typedef OrtStatus* (*FnSetInterOpThreads)(OrtSessionOptions*, int);
typedef OrtStatus* (*FnCreateTensorWithData)(const OrtMemoryInfo*, void*, size_t, const int64_t*,
                                             size_t, int, OrtValue**);
typedef OrtStatus* (*FnGetTensorMutableData)(OrtValue*, void**);
typedef OrtStatus* (*FnGetTensorElementType)(const OrtTensorTypeAndShapeInfo*, int*);
typedef OrtStatus* (*FnGetDimensionsCount)(const OrtTensorTypeAndShapeInfo*, size_t*);
typedef OrtStatus* (*FnGetDimensions)(const OrtTensorTypeAndShapeInfo*, int64_t*, size_t);
typedef OrtStatus* (*FnGetTensorTypeAndShape)(const OrtValue*, OrtTensorTypeAndShapeInfo**);
typedef OrtStatus* (*FnCreateCpuMemoryInfo)(int, int, OrtMemoryInfo**);
typedef void (*FnReleaseEnv)(OrtEnv*);
typedef void (*FnReleaseStatus)(OrtStatus*);
typedef void (*FnReleaseMemoryInfo)(OrtMemoryInfo*);
typedef void (*FnReleaseSession)(OrtSession*);
typedef void (*FnReleaseValue)(OrtValue*);
typedef void (*FnReleaseTensorTypeAndShapeInfo)(OrtTensorTypeAndShapeInfo*);
typedef void (*FnReleaseSessionOptions)(OrtSessionOptions*);
typedef OrtStatus* (*FnAddSessionConfigEntry)(OrtSessionOptions*, const char*, const char*);

typedef struct OrtVtable {
  FnGetErrorMessage GetErrorMessage;
  FnCreateEnv CreateEnv;
  FnCreateSession CreateSession;
  FnCreateSessionFromArray CreateSessionFromArray;
  FnRun Run;
  FnCreateSessionOptions CreateSessionOptions;
  FnSetGraphOptLevel SetGraphOptLevel;
  FnSetIntraOpThreads SetIntraOpThreads;
  FnSetInterOpThreads SetInterOpThreads;
  FnCreateTensorWithData CreateTensorWithData;
  FnGetTensorMutableData GetTensorMutableData;
  FnGetTensorElementType GetTensorElementType;
  FnGetDimensionsCount GetDimensionsCount;
  FnGetDimensions GetDimensions;
  FnGetTensorTypeAndShape GetTensorTypeAndShape;
  FnCreateCpuMemoryInfo CreateCpuMemoryInfo;
  FnReleaseEnv ReleaseEnv;
  FnReleaseStatus ReleaseStatus;
  FnReleaseMemoryInfo ReleaseMemoryInfo;
  FnReleaseSession ReleaseSession;
  FnReleaseValue ReleaseValue;
  FnReleaseTensorTypeAndShapeInfo ReleaseTensorTypeAndShapeInfo;
  FnReleaseSessionOptions ReleaseSessionOptions;
  FnAddSessionConfigEntry AddSessionConfigEntry;  // NULL on ORT API < v17
} OrtVtable;

static _Thread_local char g_err[512];

static void set_err(const char* fmt, ...) {
  va_list ap;
  va_start(ap, fmt);
  vsnprintf(g_err, sizeof(g_err), fmt, ap);
  va_end(ap);
}

static int check_status(const OrtVtable* api, OrtStatus* st, const char* ctx) {
  if (st == NULL) return 0;
  const char* msg = api->GetErrorMessage(st);
  set_err("%s: %s", ctx, msg ? msg : "unknown ORT error");
  api->ReleaseStatus(st);
  return -1;
}

static int populate_vtable(const void* raw_api, uint32_t api_ver, OrtVtable* dst) {
  const void* const* slots = (const void* const*)raw_api;
#define LOAD_SLOT(field, idx)                                        \
  do {                                                               \
    const void* p = slots[(idx)];                                    \
    if (p == NULL) {                                                 \
      set_err("ORT vtable slot %d (%s) is NULL", (idx), #field);     \
      return -1;                                                     \
    }                                                                \
    memcpy(&dst->field, &p, sizeof(void*));                          \
  } while (0)

  LOAD_SLOT(GetErrorMessage, SLOT_GET_ERROR_MESSAGE);
  LOAD_SLOT(CreateEnv, SLOT_CREATE_ENV);
  LOAD_SLOT(CreateSession, SLOT_CREATE_SESSION);
  LOAD_SLOT(CreateSessionFromArray, SLOT_CREATE_SESSION_FROM_ARRAY);
  LOAD_SLOT(Run, SLOT_RUN);
  LOAD_SLOT(CreateSessionOptions, SLOT_CREATE_SESSION_OPTIONS);
  LOAD_SLOT(SetGraphOptLevel, SLOT_SET_GRAPH_OPT_LEVEL);
  LOAD_SLOT(SetIntraOpThreads, SLOT_SET_INTRA_OP_THREADS);
  LOAD_SLOT(SetInterOpThreads, SLOT_SET_INTER_OP_THREADS);
  LOAD_SLOT(CreateTensorWithData, SLOT_CREATE_TENSOR_WITH_DATA);
  LOAD_SLOT(GetTensorMutableData, SLOT_GET_TENSOR_MUTABLE_DATA);
  LOAD_SLOT(GetTensorElementType, SLOT_GET_TENSOR_ELEMENT_TYPE);
  LOAD_SLOT(GetDimensionsCount, SLOT_GET_DIMENSIONS_COUNT);
  LOAD_SLOT(GetDimensions, SLOT_GET_DIMENSIONS);
  LOAD_SLOT(GetTensorTypeAndShape, SLOT_GET_TENSOR_TYPE_AND_SHAPE);
  LOAD_SLOT(CreateCpuMemoryInfo, SLOT_CREATE_CPU_MEMORY_INFO);
  LOAD_SLOT(ReleaseEnv, SLOT_RELEASE_ENV);
  LOAD_SLOT(ReleaseStatus, SLOT_RELEASE_STATUS);
  LOAD_SLOT(ReleaseMemoryInfo, SLOT_RELEASE_MEMORY_INFO);
  LOAD_SLOT(ReleaseSession, SLOT_RELEASE_SESSION);
  LOAD_SLOT(ReleaseValue, SLOT_RELEASE_VALUE);
  LOAD_SLOT(ReleaseTensorTypeAndShapeInfo, SLOT_RELEASE_TENSOR_TYPE_AND_SHAPE_INFO);
  LOAD_SLOT(ReleaseSessionOptions, SLOT_RELEASE_SESSION_OPTIONS);
#undef LOAD_SLOT
  if (api_ver >= 17) {
    const void* p = slots[SLOT_ADD_SESSION_CONFIG_ENTRY];
    if (p != NULL) {
      memcpy(&dst->AddSessionConfigEntry, &p, sizeof(void*));
    }
  }
  return 0;
}

static pthread_mutex_t g_ort_mu = PTHREAD_MUTEX_INITIALIZER;
static int g_ort_loaded = 0;
static void* g_ort_handle = NULL;
static OrtVtable g_api;
static OrtEnv* g_env = NULL;

static int load_ort_locked(const char* explicit_lib) {
  if (g_ort_loaded) return 0;

  const char* candidates[8];
  int n = 0;
  if (explicit_lib != NULL && explicit_lib[0] != '\0') {
    candidates[n++] = explicit_lib;
  }
  const char* env_lib = getenv("QUACK_ORT_LIB");
  if (env_lib != NULL && env_lib[0] != '\0') {
    candidates[n++] = env_lib;
  }
  candidates[n++] = "/opt/quack/speaker/lib/libonnxruntime.so";
  candidates[n++] = "/opt/speaker/lib/libonnxruntime.so";
  candidates[n++] = "/usr/lib/aarch64-linux-gnu/libonnxruntime.so";
  candidates[n++] = "libonnxruntime.so";
#ifdef __APPLE__
  candidates[n++] = "libonnxruntime.dylib";
#endif

  char last_err[512] = "no compatible libonnxruntime found";
  for (int i = 0; i < n; ++i) {
    void* handle = dlopen(candidates[i], RTLD_LAZY | RTLD_LOCAL);
    if (handle == NULL) {
      const char* e = dlerror();
      if (e != NULL) {
        snprintf(last_err, sizeof(last_err), "dlopen(%s): %s", candidates[i], e);
      }
      continue;
    }

    OrtGetApiBaseFn get_base = NULL;
    *(void**)(&get_base) = dlsym(handle, "OrtGetApiBase");
    if (get_base == NULL) {
      snprintf(last_err, sizeof(last_err), "%s missing OrtGetApiBase", candidates[i]);
      dlclose(handle);
      continue;
    }
    const OrtApiBase* base = get_base();
    if (base == NULL || base->GetApi == NULL) {
      snprintf(last_err, sizeof(last_err), "%s OrtGetApiBase() returned NULL", candidates[i]);
      dlclose(handle);
      continue;
    }
    uint32_t api_ver = 17;
    const void* raw_api = base->GetApi(17);
    if (raw_api == NULL) {
      api_ver = 1;
      raw_api = base->GetApi(1);
    }
    if (raw_api == NULL) {
      snprintf(last_err, sizeof(last_err), "%s GetApi(17/1) returned NULL", candidates[i]);
      dlclose(handle);
      continue;
    }

    OrtVtable cand_api;
    memset(&cand_api, 0, sizeof(cand_api));
    if (populate_vtable(raw_api, api_ver, &cand_api) != 0) {
      snprintf(last_err, sizeof(last_err), "%.200s: %.280s", candidates[i], g_err);
      dlclose(handle);
      continue;
    }

    OrtEnv* cand_env = NULL;
    if (check_status(&cand_api, cand_api.CreateEnv(QUACK_ORT_LOG_WARNING, "quack-ort", &cand_env),
                     "CreateEnv") != 0) {
      snprintf(last_err, sizeof(last_err), "%.200s: %.280s", candidates[i], g_err);
      dlclose(handle);
      continue;
    }

    g_ort_handle = handle;
    g_api = cand_api;
    g_env = cand_env;
    g_ort_loaded = 1;
    return 0;
  }

  set_err("%s", last_err);
  return -1;
}

struct QuackOrtSession {
  OrtSession* session;
  OrtMemoryInfo* mem_info;
};

const char* ort_last_error(void) { return g_err; }

static QuackOrtSession* open_session(const char* model_path, const uint8_t* bytes, size_t len,
                                     const char* ort_lib_path, int intra_threads) {
  g_err[0] = '\0';
  if ((bytes == NULL || len == 0) && (model_path == NULL || model_path[0] == '\0')) {
    set_err("empty model_path");
    return NULL;
  }

  pthread_mutex_lock(&g_ort_mu);
  int rc = load_ort_locked(ort_lib_path);
  pthread_mutex_unlock(&g_ort_mu);
  if (rc != 0) return NULL;

  OrtSessionOptions* opts = NULL;
  if (check_status(&g_api, g_api.CreateSessionOptions(&opts), "CreateSessionOptions") != 0) {
    return NULL;
  }

  int threads = intra_threads < 1 ? 1 : (intra_threads > 8 ? 8 : intra_threads);
  if (check_status(&g_api, g_api.SetIntraOpThreads(opts, threads), "SetIntraOpThreads") != 0 ||
      check_status(&g_api, g_api.SetInterOpThreads(opts, 1), "SetInterOpThreads") != 0 ||
      check_status(&g_api, g_api.SetGraphOptLevel(opts, QUACK_ORT_ENABLE_ALL),
                   "SetGraphOptLevel") != 0) {
    g_api.ReleaseSessionOptions(opts);
    return NULL;
  }

  // Disable ORT intra/inter-op worker spin-waiting between periodic wake evaluations so idle
  // pool threads sleep in the kernel instead of burning ~8x worker CPU on Cortex-A53.
  if (g_api.AddSessionConfigEntry != NULL) {
    if (check_status(&g_api,
                     g_api.AddSessionConfigEntry(opts, "session.intra_op.allow_spinning", "0"),
                     "AddSessionConfigEntry(intra_op.allow_spinning)") != 0 ||
        check_status(&g_api,
                     g_api.AddSessionConfigEntry(opts, "session.inter_op.allow_spinning", "0"),
                     "AddSessionConfigEntry(inter_op.allow_spinning)") != 0) {
      g_api.ReleaseSessionOptions(opts);
      return NULL;
    }
  }

  OrtSession* session = NULL;
  OrtStatus* created = bytes != NULL
      ? g_api.CreateSessionFromArray(g_env, bytes, len, opts, &session)
      : g_api.CreateSession(g_env, model_path, opts, &session);
  if (check_status(&g_api, created, "CreateSession") != 0) {
    g_api.ReleaseSessionOptions(opts);
    return NULL;
  }
  g_api.ReleaseSessionOptions(opts);

  OrtMemoryInfo* mem_info = NULL;
  if (check_status(&g_api,
                   g_api.CreateCpuMemoryInfo(QUACK_ORT_ARENA_ALLOCATOR, QUACK_ORT_MEM_TYPE_DEFAULT,
                                             &mem_info),
                   "CreateCpuMemoryInfo") != 0) {
    g_api.ReleaseSession(session);
    return NULL;
  }

  QuackOrtSession* s = (QuackOrtSession*)calloc(1, sizeof(QuackOrtSession));
  if (s == NULL) {
    g_api.ReleaseMemoryInfo(mem_info);
    g_api.ReleaseSession(session);
    set_err("out of memory");
    return NULL;
  }
  s->session = session;
  s->mem_info = mem_info;
  return s;
}

QuackOrtSession* ort_session_new(const char* model_path, const char* ort_lib_path,
                                 int intra_threads) {
  return open_session(model_path, NULL, 0, ort_lib_path, intra_threads);
}

// Silero v6.3. Keep a private 64-sample context and two recurrent states.
// Pre-bind input and output shapes once. No borrowed caller memory survives Run.
struct QuackSpeechModel {
  QuackOrtSession* engine;
  float window[64 + 512];
  float state[2 * 128];
  float next_state[2 * 128];
  float score;
  int64_t rate;
  OrtValue* in[3];
  OrtValue* out[2];
};

void speech_model_free(QuackSpeechModel* model) {
  if (!model) return;
  for (size_t i = 0; i < 3; ++i) if (model->in[i]) g_api.ReleaseValue(model->in[i]);
  for (size_t i = 0; i < 2; ++i) if (model->out[i]) g_api.ReleaseValue(model->out[i]);
  ort_session_free(model->engine);
  free(model);
}

QuackSpeechModel* speech_model_new(const uint8_t* bytes, size_t len, const char* ort_lib_path) {
  QuackSpeechModel* m = calloc(1, sizeof(*m));
  if (!m) return NULL;
  m->engine = open_session(NULL, bytes, len, ort_lib_path, 1);
  if (!m->engine) {
    free(m);
    return NULL;
  }
  m->rate = 16000;
  const int64_t input[] = {1, 576}, recurrent[] = {2, 1, 128}, scalar[] = {1, 1};
  const OrtMemoryInfo* mem = m->engine->mem_info;
  if (check_status(&g_api, g_api.CreateTensorWithData(mem, m->window, sizeof(m->window), input, 2,
          QUACK_ONNX_TENSOR_FLOAT, &m->in[0]), "speech input") ||
      check_status(&g_api, g_api.CreateTensorWithData(mem, m->state, sizeof(m->state), recurrent, 3,
          QUACK_ONNX_TENSOR_FLOAT, &m->in[1]), "speech state") ||
      check_status(&g_api, g_api.CreateTensorWithData(mem, &m->rate, sizeof(m->rate), scalar, 0,
          QUACK_ONNX_TENSOR_INT64, &m->in[2]), "speech rate") ||
      check_status(&g_api, g_api.CreateTensorWithData(mem, &m->score, sizeof(m->score), scalar, 2,
          QUACK_ONNX_TENSOR_FLOAT, &m->out[0]), "speech score") ||
      check_status(&g_api, g_api.CreateTensorWithData(mem, m->next_state, sizeof(m->next_state), recurrent, 3,
          QUACK_ONNX_TENSOR_FLOAT, &m->out[1]), "speech next state")) {
    speech_model_free(m);
    return NULL;
  }
  return m;
}

void speech_model_reset(QuackSpeechModel* m) {
  if (!m) return;
  memset(m->window, 0, sizeof(m->window));
  memset(m->state, 0, sizeof(m->state));
  memset(m->next_state, 0, sizeof(m->next_state));
}

int speech_model_predict(QuackSpeechModel* m, const int16_t* frame, float* probability) {
  if (!m || !frame || !probability) return -1;
  for (size_t i = 0; i < 512; ++i) m->window[i + 64] = frame[i] / 32768.0f;
  const char* in[] = {"input", "state", "sr"};
  const char* out[] = {"output", "stateN"};
  const OrtValue* values[] = {m->in[0], m->in[1], m->in[2]};
  if (check_status(&g_api, g_api.Run(m->engine->session, NULL, in, values, 3, out, 2, m->out),
                   "speech inference") != 0) return -1;
  if (!(m->score >= 0 && m->score <= 1)) return -1;
  memcpy(m->window, m->window + 512, 64 * sizeof(float));
  memcpy(m->state, m->next_state, sizeof(m->state));
  *probability = m->score;
  return 0;
}

int whisper_enc_session_run(QuackOrtSession* sess, const float* mel, int64_t num_frames,
                            float* out_hidden, size_t out_capacity, size_t* out_frames,
                            size_t* out_dims) {
  g_err[0] = '\0';
  if (sess == NULL || mel == NULL || num_frames < 2 || (num_frames % 2) != 0 ||
      num_frames > 3000 || out_hidden == NULL || out_frames == NULL || out_dims == NULL) {
    set_err("invalid arguments to whisper_enc_session_run (num_frames=%lld)",
            (long long)num_frames);
    return -1;
  }

  size_t nf = (size_t)num_frames;
  if (nf > SIZE_MAX / (80 * sizeof(float))) {
    set_err("num_frames overflow (%lld)", (long long)num_frames);
    return -1;
  }
  size_t mel_bytes = nf * 80 * sizeof(float);
  int64_t mel_shape[3] = {1, 80, num_frames};

  OrtValue* mel_val = NULL;
  OrtValue* outputs[1] = {NULL};
  OrtTensorTypeAndShapeInfo* shape_info = NULL;
  int rc = -1;

  if (check_status(&g_api,
                   g_api.CreateTensorWithData(sess->mem_info, (void*)mel, mel_bytes, mel_shape, 3,
                                              QUACK_ONNX_TENSOR_FLOAT, &mel_val),
                   "CreateTensor(mel)") != 0) {
    goto cleanup;
  }

  const char* in_names[1] = {"mel"};
  const OrtValue* in_vals[1] = {mel_val};
  const char* out_names[1] = {"n_layer_cross_v"};

  if (check_status(&g_api, g_api.Run(sess->session, NULL, in_names, in_vals, 1, out_names, 1,
                                     outputs),
                   "Run(whisper_enc)") != 0) {
    goto cleanup;
  }

  if (outputs[0] == NULL) {
    set_err("ORT returned NULL n_layer_cross_v tensor");
    goto cleanup;
  }
  if (check_status(&g_api, g_api.GetTensorTypeAndShape(outputs[0], &shape_info),
                   "GetTensorTypeAndShape(n_layer_cross_v)") != 0) {
    goto cleanup;
  }
  int elem_type = 0;
  if (check_status(&g_api, g_api.GetTensorElementType(shape_info, &elem_type),
                   "GetTensorElementType(n_layer_cross_v)") != 0) {
    goto cleanup;
  }
  if (elem_type != QUACK_ONNX_TENSOR_FLOAT) {
    set_err("unexpected n_layer_cross_v element type %d (expected float32=%d)", elem_type,
            QUACK_ONNX_TENSOR_FLOAT);
    goto cleanup;
  }
  size_t ndims = 0;
  if (check_status(&g_api, g_api.GetDimensionsCount(shape_info, &ndims), "GetDimensionsCount") !=
          0 ||
      ndims != 4) {
    set_err("unexpected n_layer_cross_v rank %zu (expected 4)", ndims);
    goto cleanup;
  }
  int64_t dims[4] = {0, 0, 0, 0};
  if (check_status(&g_api, g_api.GetDimensions(shape_info, dims, 4), "GetDimensions") != 0) {
    goto cleanup;
  }
  if (dims[0] < 2 || dims[1] != 1 || dims[2] <= 0 || dims[3] <= 0) {
    set_err("invalid n_layer_cross_v dims [%lld, %lld, %lld, %lld]", (long long)dims[0],
            (long long)dims[1], (long long)dims[2], (long long)dims[3]);
    goto cleanup;
  }

  size_t n_layers = (size_t)dims[0];
  size_t te = (size_t)dims[2];
  size_t d = (size_t)dims[3];
  if (d > SIZE_MAX / 2) {
    set_err("hidden dim overflow (%zu)", d);
    goto cleanup;
  }
  size_t out_d = d * 2;
  if (te > SIZE_MAX / out_d) {
    set_err("output element count overflow (%zu * %zu)", te, out_d);
    goto cleanup;
  }
  size_t total_out = te * out_d;
  if (total_out > out_capacity) {
    set_err("whisper_enc output buffer too small (%zu < %zu)", out_capacity, total_out);
    goto cleanup;
  }
  // Checked stride for layer indexing into `[n_layers, 1, te, d]`.
  if (te > SIZE_MAX / d) {
    set_err("layer stride overflow (%zu * %zu)", te, d);
    goto cleanup;
  }
  size_t layer_stride = te * d;
  if (n_layers > SIZE_MAX / layer_stride) {
    set_err("tensor total size overflow");
    goto cleanup;
  }

  void* cv_raw = NULL;
  if (check_status(&g_api, g_api.GetTensorMutableData(outputs[0], &cv_raw),
                   "GetTensorMutableData(n_layer_cross_v)") != 0 ||
      cv_raw == NULL) {
    goto cleanup;
  }
  const float* cv = (const float*)cv_raw;
  const float* top = cv + (n_layers - 1) * layer_stride;
  const float* prev = cv + (n_layers - 2) * layer_stride;
  for (size_t t = 0; t < te; ++t) {
    float* dst = out_hidden + t * out_d;
    memcpy(dst, top + t * d, d * sizeof(float));
    memcpy(dst + d, prev + t * d, d * sizeof(float));
  }

  *out_frames = te;
  *out_dims = out_d;
  rc = 0;

cleanup:
  if (shape_info != NULL) g_api.ReleaseTensorTypeAndShapeInfo(shape_info);
  if (outputs[0] != NULL) g_api.ReleaseValue(outputs[0]);
  if (mel_val != NULL) g_api.ReleaseValue(mel_val);
  return rc;
}

void ort_session_free(QuackOrtSession* sess) {
  if (sess == NULL) return;
  if (sess->mem_info != NULL) g_api.ReleaseMemoryInfo(sess->mem_info);
  if (sess->session != NULL) g_api.ReleaseSession(sess->session);
  free(sess);
}
