// A small C surface over whisper.cpp for Dart FFI. It mirrors src/transcribe.rs on the
// desktop: pick the most likely configured language, then decode with the glossary prompt.

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <mutex>
#include <string>
#include <vector>

#include <sched.h>

#include <android/log.h>

#if defined(__aarch64__)
#include <asm/hwcap.h>
#include <sys/auxv.h>
#endif

#include "ggml-backend.h"
#include "whisper.h"
#ifdef PICKSCRIBE_NPU
#include "ggml-hexagon.h"
#endif

#define PS_API extern "C" __attribute__((visibility("default")))

// The CPU threads that work beside the NPU.
constexpr int32_t kNpuThreads = 2;
// Segments Whisper marks as non-speech at or above this probability are dropped.
constexpr float kNoSpeechDrop = 0.80f;
// Very short clips (<= 1 s, such as trailing noise bursts or breaths) whose average token
// probability is below this threshold are hallucinations rather than real words.
constexpr int32_t kShortClipMaxSamples = WHISPER_SAMPLE_RATE;
constexpr float kShortClipMinAvgProb = 0.65f;
// Short clips (<= 1.5 s) emitting physically impossible character rates (> 35 chars/s + 18)
// below this confidence are prompt-echo hallucinations rather than spoken speech.
constexpr int32_t kEchoClipMaxSamples = WHISPER_SAMPLE_RATE * 3 / 2;
constexpr float kEchoClipMinAvgProb = 0.80f;

// From whisper-pickscribe.patch: encode µs, decode µs, prompt µs, logprob fallbacks,
// entropy fallbacks, and encoder runs, added up over the life of the state.
extern "C" void whisper_pickscribe_counters(struct whisper_state *state, int64_t *out);

// A loaded model with the state that every dictation reuses, so the compute buffers are
// allocated once. `abort` stops a transcription in progress.
struct Model {
    whisper_context *ctx;
    whisper_state *state;
    bool npu;
    std::atomic<bool> abort{false};
};

namespace {

// Full NPU clocks while busy. Between dictations the NPU may slow down and sleep, since the
// model stays loaded for a few minutes after each dictation.
void set_npu_busy(bool npu, bool busy) {
#ifdef PICKSCRIBE_NPU
    if (npu) ggml_backend_hexagon_set_busy(busy);
#else
    (void)npu;
    (void)busy;
#endif
}

// Holds full NPU clocks for one transcription.
class NpuBusy {
  public:
    explicit NpuBusy(bool npu) : npu_(npu) { set_npu_busy(npu_, true); }
    ~NpuBusy() { set_npu_busy(npu_, false); }
    NpuBusy(const NpuBusy &) = delete;
    NpuBusy &operator=(const NpuBusy &) = delete;

  private:
    bool npu_;
};

std::vector<std::string> split_codes(const char *list) {
    std::vector<std::string> codes;
    std::string current;
    for (const char *c = list; c != nullptr && *c != '\0'; ++c) {
        if (*c == ',') {
            if (!current.empty()) codes.push_back(current);
            current.clear();
        } else {
            current.push_back(*c);
        }
    }
    if (!current.empty()) codes.push_back(current);
    return codes;
}

// The encoder window, in 20 ms steps, that covers the clip with room to spare. The default
// 30 s window made short clips five times slower on a Galaxy S25 Ultra. Tighter windows than
// this made the large models repeat words in the same tests.
int32_t window_for(whisper_context *ctx, int32_t n_samples) {
    const int32_t steps = n_samples / (2 * WHISPER_HOP_LENGTH) + 150;
    return std::min(std::max(steps, 350), whisper_n_audio_ctx(ctx));
}

// Caps decoded tokens proportionally to clip length so short silent or noisy tails cannot
// spiral into long hallucinated paragraphs.
int32_t max_tokens_for(int32_t n_samples) {
    const int32_t seconds_ceil = (n_samples + WHISPER_SAMPLE_RATE - 1) / WHISPER_SAMPLE_RATE;
    return std::min(std::max(seconds_ceil * 16 + 24, 48), 256);
}

// whisper_full sets the audio window only after its own language detection, and the API has
// no other way to set it. Stopping whisper_full before it encodes leaves the window and the
// mel of the clip in the state, ready for detection.
bool set_window(whisper_context *ctx, whisper_state *state, const float *pcm, int32_t n_samples,
                int32_t window, int32_t threads) {
    whisper_full_params params = whisper_full_default_params(WHISPER_SAMPLING_GREEDY);
    params.language = "en";
    params.n_threads = threads;
    params.audio_ctx = window;
    params.print_progress = false;
    params.encoder_begin_callback = [](whisper_context *, whisper_state *, void *) {
        return false;
    };
    return whisper_full_with_state(ctx, state, params, pcm, n_samples) == 0;
}

// Free detection over all languages mislabels short Portuguese clips as Spanish or Galician
// too often, so only the configured languages compete. Expects the clip's mel and window in
// the state, from set_window.
const char *pick_language(whisper_context *ctx, whisper_state *state,
                          const std::vector<std::string> &codes, int32_t threads) {
    if (codes.empty()) return "auto";
    std::vector<float> probabilities(whisper_lang_max_id() + 1, 0.0f);
    if (whisper_lang_auto_detect_with_state(ctx, state, 0, threads, probabilities.data()) < 0) {
        return nullptr;
    }
    int best = -1;
    for (const auto &code : codes) {
        const int id = whisper_lang_id(code.c_str());
        if (id >= 0 && (best < 0 || probabilities[id] > probabilities[best])) best = id;
    }
    return best < 0 ? "auto" : whisper_lang_str(best);
}

bool should_abort(void *model) {
    return static_cast<Model *>(model)->abort.load(std::memory_order_relaxed);
}

char *copy_string(const std::string &text) {
    char *out = static_cast<char *>(std::malloc(text.size() + 1));
    if (out != nullptr) std::memcpy(out, text.c_str(), text.size() + 1);
    return out;
}

}  // namespace

// Returns 1 when the CPU has the instructions ggml was built for. This file is built without
// them, so the check itself runs on any arm64 phone.
PS_API int32_t ps_supported() {
#if defined(__aarch64__)
    const unsigned long caps = getauxval(AT_HWCAP);
    return (caps & HWCAP_ASIMDDP) != 0 && (caps & HWCAP_FPHP) != 0 ? 1 : 0;
#else
    return 1;
#endif
}

// Counts the big cores the calling thread may run on: the CPUs in its affinity mask whose
// capacity is at least 70% of the highest. Android keeps the prime core and sometimes more
// out of an accessibility service's set, and Whisper threads on little cores slow down the
// whole decode. A CPU whose capacity cannot be read does not count, since it may be a little
// core. When no capacity can be read, half of the CPUs in the mask count, since some of them
// may be little cores. Returns 0 on error.
PS_API int32_t ps_big_cores() {
    cpu_set_t set;
    CPU_ZERO(&set);
    if (sched_getaffinity(0, sizeof(set), &set) != 0) return 0;
    std::vector<long> capacities;
    for (int cpu = 0; cpu < CPU_SETSIZE; ++cpu) {
        if (!CPU_ISSET(cpu, &set)) continue;
        std::ifstream file("/sys/devices/system/cpu/cpu" + std::to_string(cpu) + "/cpu_capacity");
        long capacity = 0;
        if (file >> capacity && capacity > 0) capacities.push_back(capacity);
    }
    if (capacities.empty()) return (CPU_COUNT(&set) + 1) / 2;
    const long highest = *std::max_element(capacities.begin(), capacities.end());
    return static_cast<int32_t>(std::count_if(capacities.begin(), capacities.end(),
                                              [highest](long c) { return c * 10 >= highest * 7; }));
}

// Every loaded model shares one NPU session, so it stays open while any of them holds it.
static std::mutex npu_lock;
static int npu_users = 0;

// Opens the Hexagon NPU of a Snapdragon phone. False for builds without the Hexagon SDK, for
// other phones, and when the NPU fails to open.
static bool open_npu() {
#ifdef PICKSCRIBE_NPU
    for (size_t i = 0; i < ggml_backend_dev_count(); ++i) {
        if (strncmp(ggml_backend_dev_name(ggml_backend_dev_get(i)), "HTP", 3) == 0) {
            const std::lock_guard<std::mutex> guard(npu_lock);
            if (!ggml_backend_hexagon_open()) return false;
            ++npu_users;
            return true;
        }
    }
#endif
    return false;
}

// Closes the NPU session once the last model on it is freed. It stops the NPU's thread and
// frees the memory the models held there.
static void close_npu(bool npu) {
#ifdef PICKSCRIBE_NPU
    if (!npu) return;
    const std::lock_guard<std::mutex> guard(npu_lock);
    if (--npu_users == 0) ggml_backend_hexagon_close();
#else
    (void)npu;
#endif
}

PS_API Model *ps_load(const char *model_path) {
    whisper_context_params params = whisper_context_default_params();
    const bool npu = open_npu();
    params.use_gpu = npu;
    // The NPU needs flash attention. On the CPU it was slower and lost words with short windows.
    params.flash_attn = npu;
    __android_log_print(ANDROID_LOG_INFO, "PickScribe", "whisper: running on the %s",
                        npu ? "NPU" : "CPU");
    whisper_context *ctx = whisper_init_from_file_with_params_no_state(model_path, params);
    if (ctx == nullptr) {
        close_npu(npu);
        return nullptr;
    }
    whisper_state *state = whisper_init_state(ctx);
    if (state == nullptr) {
        whisper_free(ctx);
        close_npu(npu);
        return nullptr;
    }
    // The NPU session starts at full clocks; each transcription gets them back.
    set_npu_busy(npu, false);
    return new Model{ctx, state, npu};
}

PS_API void ps_unload(Model *model) {
    whisper_free_state(model->state);
    whisper_free(model->ctx);
    close_npu(model->npu);
    delete model;
}

// Any thread may call this. Set it before a transcription starts and clear it before the next
// one; a transcription that sees it returns 5.
PS_API void ps_set_abort(Model *model, int32_t abort) {
    model->abort.store(abort != 0, std::memory_order_relaxed);
}

// Transcribes 16 kHz mono audio. `languages` is a comma-separated list of codes, and
// `prompt` may be empty. A beam size of 1 or less decodes greedily. On success, returns 0,
// stores the text in `*out_text`, to free with ps_free_string, and the language code in
// `*out_language`, which needs no freeing.
PS_API int32_t ps_transcribe(Model *model, const float *pcm, int32_t n_samples,
                             const char *languages, const char *prompt, int32_t threads,
                             int32_t beam_size, char **out_text, const char **out_language) {
    if (should_abort(model)) return 5;
    // whisper_full skips clips under 100 ms, and with no new mel it would read the last clip's.
    if (n_samples < WHISPER_SAMPLE_RATE / 10) {
        *out_text = copy_string("");
        *out_language = "auto";
        return *out_text == nullptr ? 4 : 0;
    }
    const NpuBusy busy(model->npu);
    // On the NPU, more than two CPU threads only spin: a Galaxy Z Fold 6 was as fast with two.
    if (model->npu) threads = std::min(threads, kNpuThreads);
    whisper_context *ctx = model->ctx;
    whisper_state *state = model->state;
    int64_t before[6];
    whisper_pickscribe_counters(state, before);
    const int64_t started = ggml_time_us();
    const int32_t window = window_for(ctx, n_samples);
    const std::vector<std::string> codes = split_codes(languages);
    const int single = codes.size() == 1 ? whisper_lang_id(codes[0].c_str()) : -1;
    const bool detect = single < 0;
    if (detect && !set_window(ctx, state, pcm, n_samples, window, threads)) return 2;
    const char *language = detect ? pick_language(ctx, state, codes, threads) : whisper_lang_str(single);
    if (language == nullptr) return 2;
    if (should_abort(model)) return 5;
    whisper_full_params params = whisper_full_default_params(
        beam_size > 1 ? WHISPER_SAMPLING_BEAM_SEARCH : WHISPER_SAMPLING_GREEDY);
    if (beam_size > 1) {
        params.beam_search.beam_size = beam_size;
        params.beam_search.patience = -1.0f;
    }
    params.language = language;
    params.initial_prompt = (prompt != nullptr && *prompt != '\0') ? prompt : nullptr;
    params.n_threads = threads;
    params.audio_ctx = window;
    params.max_tokens = max_tokens_for(n_samples);
    params.no_context = true;
    // Keep timestamps enabled internally (without printing them) so whisper.cpp computes real
    // no_speech_prob values and grounds decoding to the clip duration.
    params.no_timestamps = false;
    params.suppress_blank = true;
    params.suppress_nst = true;
    params.print_special = false;
    params.print_progress = false;
    params.print_realtime = false;
    params.print_timestamps = false;
    params.abort_callback = should_abort;
    params.abort_callback_user_data = model;
    // After detection the state holds the clip's mel and its encoding, and the patched
    // whisper_full reuses both when it gets no new samples.
    if (whisper_full_with_state(ctx, state, params, detect ? nullptr : pcm, detect ? 0 : n_samples) != 0) {
        return should_abort(model) ? 5 : 3;
    }
    // Timings only: logs never hold dictated text.
    int64_t after[6];
    whisper_pickscribe_counters(state, after);
    __android_log_print(ANDROID_LOG_INFO, "PickScribe",
                        "whisper: %d ms audio, window %d, %d threads, %lld ms in all, encode %lld ms "
                        "in %lld runs, decode %lld ms, prompt %lld ms, fallbacks %lld logprob %lld "
                        "entropy",
                        n_samples / 16, window, threads,
                        (long long)((ggml_time_us() - started) / 1000),
                        (long long)((after[0] - before[0]) / 1000), (long long)(after[5] - before[5]),
                        (long long)((after[1] - before[1]) / 1000),
                        (long long)((after[2] - before[2]) / 1000), (long long)(after[3] - before[3]),
                        (long long)(after[4] - before[4]));
    std::string text;
    const int segments = whisper_full_n_segments_from_state(state);
    const whisper_token eot = whisper_token_eot(ctx);
    for (int i = 0; i < segments; ++i) {
        if (whisper_full_get_segment_no_speech_prob_from_state(state, i) >= kNoSpeechDrop) {
            continue;
        }
        const char *seg_text = whisper_full_get_segment_text_from_state(state, i);
        if (n_samples <= kEchoClipMaxSamples) {
            const int n_tokens = whisper_full_n_tokens_from_state(state, i);
            float sum = 0.0f;
            int count = 0;
            for (int t = 0; t < n_tokens; ++t) {
                const whisper_token_data data = whisper_full_get_token_data_from_state(state, i, t);
                if (data.id < eot) {
                    sum += data.p;
                    ++count;
                }
            }
            if (count > 0) {
                const float avg = sum / static_cast<float>(count);
                if (n_samples <= kShortClipMaxSamples && avg < kShortClipMinAvgProb) {
                    continue;
                }
                const size_t max_chars =
                    static_cast<size_t>(static_cast<float>(n_samples) / WHISPER_SAMPLE_RATE * 35.0f + 18.0f);
                if (seg_text != nullptr && std::strlen(seg_text) > max_chars && avg < kEchoClipMinAvgProb) {
                    continue;
                }
            }
        }
        if (seg_text != nullptr) text += seg_text;
    }
    *out_text = copy_string(text);
    *out_language = language;
    return *out_text == nullptr ? 4 : 0;
}

PS_API void ps_free_string(char *text) { std::free(text); }
