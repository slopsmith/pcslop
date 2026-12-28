// Runs the suites of nxdk_pgraph_tests on the host. This stands in for pbkit
// (nxdk/lib/pbkit, MIT, by Guillaume Lamonoca, espes, Jannik Vogel, Stefan
// Schmidt, Lucas Jansson and Erik Abair), whose start-up state and buffer
// layout it follows, and for the kernel: memory comes from the VRAM the runner
// gives, and pushed methods go to the runner's callback.
#include <SDL.h>
#include <SDL_image.h>
#include <pbkit/pbkit.h>
#include <sys/stat.h>
#include <unistd.h>

#include <chrono>
#include <cstdarg>
#include <cstring>
#include <map>
#include <stdexcept>
#include <string>

#include "debug_output.h"
#include "file_util.h"
#include "fpng/src/fpng.h"
#include "ftp_logger.h"
#include "pbkpp_assert.h"
#include "shims.h"
#include "third_party/gpu_m2m.h"

static golden_host host;
static std::string resources, output;

// Memory

static constexpr size_t kVram = 64 << 20;
static std::map<size_t, size_t> blocks;

void *MmAllocateContiguousMemoryEx(size_t size, size_t, size_t, size_t align, uint32_t) {
  align = align < 4096 ? 4096 : align;
  size = (size + 4095) & ~size_t(4095);
  size_t at = 1 << 20;
  for (auto &[start, length] : blocks) {
    if (at + size <= start) break;
    at = (start + length + align - 1) & ~(align - 1);
  }
  if (at + size > MAXRAM) return nullptr;
  blocks[at] = size;
  return host.vram + at;
}

void *MmAllocateContiguousMemory(size_t size) { return MmAllocateContiguousMemoryEx(size, 0, 0, 0, 0); }
// The tests free vertices right after they queued the drawing. The Xbox is done with them before the next ones.
void MmFreeContiguousMemory(void *p) {
  host.idle(host.context);
  blocks.erase(static_cast<uint8_t *>(p) - host.vram);
}
size_t MmGetPhysicalAddress(void *p) { return static_cast<uint8_t *>(p) - host.vram; }

// Kernel

uint64_t KeQueryPerformanceCounter() { return std::chrono::steady_clock::now().time_since_epoch().count(); }
uint32_t GetTickCount() { return static_cast<uint32_t>(KeQueryPerformanceCounter() / 1000000); }
void Sleep(uint32_t) { host.idle(host.context); }
int SwitchToThread() { return 0; }
uint32_t GetLastError() { return ERROR_ALREADY_EXISTS; }

void DbgPrint(const char *format, ...) {
  if (!getenv("GOLDEN_LOG")) return;
  va_list args;
  va_start(args, format);
  vfprintf(stderr, format, args);
  va_end(args);
}

volatile uint32_t *golden_video_register(uint32_t) {
  static uint32_t zero;
  return &(zero = 0);
}

void *golden_pointer(uint32_t address) { return host.vram + (address & (kVram - 1)); }

const char *golden_path(const char *path) {
  static std::string out;
  std::string p = path;
  for (auto &c : p) c = c == '\\' ? '/' : c;
  if (p.size() > 2 && p[1] == ':') p = ((p[0] | 32) == 'd' ? resources : output) + p.substr(2);
  out = p;
  return out.c_str();
}

int CreateDirectory(const char *path, void *) { return mkdir(golden_path(path), 0755) == 0; }

BOOL InstallCacheFile(LPCSTR, LPCSTR, BOOL) { return FALSE; }

extern "C" void _putchar(char c) { putchar(c); }

[[noreturn]] void PrintAssertAndWaitForever(const char *code, const char *file, uint32_t line) {
  throw std::runtime_error(std::string(code) + " at " + file + ":" + std::to_string(line));
}

void PBKitPlusPlus::PBKPP_PrintAssertAndWaitForever(const char *code, const char *file, uint32_t line) {
  PrintAssertAndWaitForever(code, file, line);
}

bool FTPLogger::Connect() { return false; }
bool FTPLogger::Disconnect() { return true; }
bool FTPLogger::IsConnected() const { return false; }
bool FTPLogger::AppendFile(const std::string &, const std::string &) { return true; }
bool FTPLogger::LogProgress(const std::string &) { return true; }
bool FTPLogger::PutFile(const std::string &, const std::string &) { return true; }

namespace fpng {
bool fpng_encode_image_to_memory(const void *pixels, uint32_t w, uint32_t h, uint32_t, std::vector<uint8_t> &out, uint32_t) {
  out.resize(w * h * 4 + 65536);
  auto surface = SDL_CreateRGBSurfaceWithFormatFrom(const_cast<void *>(pixels), w, h, 32, w * 4, SDL_PIXELFORMAT_ABGR8888);
  auto rw = SDL_RWFromMem(out.data(), static_cast<int>(out.size()));
  bool ok = IMG_SavePNG_RW(surface, rw, 0) == 0;
  out.resize(SDL_RWtell(rw));
  SDL_RWclose(rw);
  SDL_FreeSurface(surface);
  return ok;
}
}  // namespace fpng

// Copies by the memory-to-memory engine

int gpum_init() { return 0; }
int gpum_done() { return 1; }
int gpum_wait() { return 0; }

void gpum_start_strided(void *dst, const void *src, uint32_t length, uint32_t lines, uint32_t pitch_in, uint32_t pitch_out,
                        uint32_t stride_in, uint32_t stride_out) {
  host.idle(host.context);
  auto from = static_cast<const uint8_t *>(src);
  auto to = static_cast<uint8_t *>(dst);
  for (uint32_t y = 0; y < lines; ++y)
    for (uint32_t x = 0; x < length; ++x) to[y * pitch_out + x * stride_out] = from[y * pitch_in + x * stride_in];
}
void gpum_start_pitched(void *dst, const void *src, uint32_t length, uint32_t lines, uint32_t pitch_in, uint32_t pitch_out) {
  gpum_start_strided(dst, src, length, lines, pitch_in, pitch_out, 1, 1);
}
void gpum_start(void *dst, const void *src, size_t n) { gpum_start_pitched(dst, src, static_cast<uint32_t>(n), 1, 0, 0); }
void *gpum_copy(void *dst, const void *src, size_t n) { return gpum_start(dst, src, n), dst; }
void *gpum_copy_wc(void *dst, const void *src, size_t n) { return gpum_start(dst, src, n), dst; }
void *gpum_copy_pitched(void *dst, const void *src, uint32_t length, uint32_t lines, uint32_t in, uint32_t out) {
  return gpum_start_pitched(dst, src, length, lines, in, out), dst;
}
void *gpum_copy_pitched_wc(void *dst, const void *src, uint32_t length, uint32_t lines, uint32_t in, uint32_t out) {
  return gpum_start_pitched(dst, src, length, lines, in, out), dst;
}

// pbkit

static constexpr uint32_t kWidth = 640, kHeight = 480, kPitch = kWidth * 4;
static constexpr uint32_t kBufferSize = kPitch * kHeight * 4;

unsigned int pb_ColorFmt = NV097_SET_SURFACE_FORMAT_COLOR_LE_A8R8G8B8;
static uint32_t pushbuffer[1 << 20];
static uint32_t put;
static uint32_t bound[8];
static std::map<uint32_t, uint32_t> classes;
static uint8_t *buffers, *zeta;
static uint32_t back;

uint32_t *pb_begin() { return pushbuffer + put; }

void pb_push_to(DWORD subchannel, uint32_t *p, DWORD command, DWORD count) { *p = count << 18 | subchannel << 13 | command; }

void pb_end(uint32_t *end) {
  for (auto p = pushbuffer + put; p < end;) {
    uint32_t header = *p++, count = header >> 18 & 0x7ff, subchannel = header >> 13 & 7, method = header & 0x1ffc;
    if (method == 0) {
      bound[subchannel] = classes[p[0]];
    } else if (bound[subchannel] == GR_CLASS_97) {
      host.methods(host.context, method, header >> 30 & 1, p, count);
    }
    p += count;
  }
  put = static_cast<uint32_t>(end - pushbuffer);
  if (put > sizeof(pushbuffer) / 8) put = 0;
}

void pb_reset() { put = 0; }
int pb_busy() { return host.idle(host.context), 0; }
DWORD pb_wait_for_vbl() { return host.idle(host.context), 0; }
void pb_wait_until_gr_not_busy() { host.idle(host.context); }
void pb_kill() {}
void pb_show_front_screen() {}
void pb_show_debug_screen() {}
void pb_assign_tile(int, DWORD, DWORD, DWORD, DWORD, DWORD, DWORD) {}
void *pb_agp_access(void *p) { return p; }

DWORD *pb_back_buffer() { return reinterpret_cast<DWORD *>(buffers + back * kBufferSize); }
DWORD pb_back_buffer_width() { return kWidth; }
DWORD pb_back_buffer_height() { return kHeight; }
DWORD pb_back_buffer_pitch() { return kPitch; }
uint8_t *pb_depth_stencil_buffer() { return zeta; }
DWORD pb_depth_stencil_pitch() { return kPitch; }
DWORD pb_depth_stencil_size() { return kBufferSize; }
void pb_get_framebuffer_tile_info(DWORD *address, DWORD *size, DWORD *pitch) {
  *address = static_cast<DWORD>(MmGetPhysicalAddress(buffers));
  *size = kBufferSize * 3;
  *pitch = kPitch;
}

static void bind_dma(uint32_t handle, uint32_t base, uint32_t limit) { host.dma(host.context, handle, base & (kVram - 1), limit); }

void pb_create_dma_ctx(DWORD id, DWORD type, DWORD base, DWORD limit, struct s_CtxDma *out) {
  *out = {id, id, type, 0};
  bind_dma(id, base, limit);
}
void pb_create_gr_ctx(int id, int type, struct s_CtxDma *out) {
  *out = {static_cast<DWORD>(id), static_cast<DWORD>(id), static_cast<DWORD>(type), 1};
  classes[id] = type;
}
void pb_bind_channel(struct s_CtxDma *) {}
void pb_bind_subchannel(uint32_t subchannel, const struct s_CtxDma *context) {
  pb_end(pb_push1_to(subchannel, pb_begin(), 0, context->ChannelID));
}
void pb_set_dma_address(const struct s_CtxDma *context, const void *address, uint32_t limit) {
  bind_dma(context->ChannelID, static_cast<uint32_t>(MmGetPhysicalAddress(const_cast<void *>(address))), limit);
}

static void push(uint32_t method, std::initializer_list<uint32_t> values) {
  auto p = pb_begin();
  pb_push(p++, method, static_cast<DWORD>(values.size()));
  for (auto v : values) *p++ = v;
  pb_end(p);
}

static uint32_t bits(float f) {
  uint32_t out;
  memcpy(&out, &f, 4);
  return out;
}

void pb_target_back_buffer() {
  bind_dma(9, static_cast<uint32_t>(MmGetPhysicalAddress(pb_back_buffer())), kBufferSize - 1);
  bind_dma(11, static_cast<uint32_t>(MmGetPhysicalAddress(pb_back_buffer())), kBufferSize - 1);
  push(NV097_SET_CONTEXT_DMA_COLOR, {9});
  push(NV097_SET_SURFACE_PITCH, {kPitch << 16 | kPitch, 0, 0});
  push(NV097_SET_SURFACE_CLIP_HORIZONTAL, {kWidth << 16, kHeight << 16});
  push(NV097_SET_CONTROL0, {0x00110001});
  push(NV097_SET_SURFACE_FORMAT, {0x100 | NV097_SET_SURFACE_FORMAT_ZETA_Z24S8 << 4 | pb_ColorFmt});
}

int pb_finished() {
  host.idle(host.context);
  back = (back + 1) % 3;
  pb_target_back_buffer();
  return 0;
}

int pb_init() {
  buffers = static_cast<uint8_t *>(MmAllocateContiguousMemoryEx(kBufferSize * 3, 0, 0, 0x4000, 0));
  zeta = static_cast<uint8_t *>(MmAllocateContiguousMemoryEx(kBufferSize, 0, 0, 0x4000, 0));
  struct s_CtxDma object;
  for (uint32_t id : {3, 4, 5, 6, 12}) pb_create_dma_ctx(id, DMA_CLASS_3D, 0, MAXRAM, &object);
  for (uint32_t id : {2, 7, 8}) {
    auto memory = MmAllocateContiguousMemory(4096);
    pb_create_dma_ctx(id, DMA_CLASS_3D, static_cast<DWORD>(MmGetPhysicalAddress(memory)), 0x1f, &object);
  }
  pb_create_dma_ctx(10, DMA_CLASS_3D, static_cast<DWORD>(MmGetPhysicalAddress(zeta)), kBufferSize - 1, &object);
  classes = {{13, GR_CLASS_97}, {14, GR_CLASS_39}, {16, GR_CLASS_9F}, {17, GR_CLASS_62}};
  for (uint32_t i = 0; i < 4; ++i) pb_end(pb_push1_to((const DWORD[]){0, 2, 3, 4}[i], pb_begin(), 0, (const DWORD[]){13, 14, 16, 17}[i]));

  push(NV097_SET_CONTEXT_DMA_NOTIFIES, {2, 3, 3});
  push(NV097_SET_CONTEXT_DMA_STATE, {4, 9, 10, 3, 3, 8, 12});
  push(NV097_SET_FLAT_SHADE_OP, {1});
  push(NV097_SET_EYE_POSITION, {0, 0, 0, bits(1)});
  push(0x16bc, {1});
  push(NV097_SET_SHADER_OTHER_STAGE_INPUT, {0x00210000});
  push(NV097_SET_SHADOW_ZSLOPE_THRESHOLD, {0x7f800000});
  push(NV097_SET_ZMIN_MAX_CONTROL, {1});
  for (uint32_t i = 0; i < 16; ++i) push(0x840 + i * 16, {i % 4 == 0 ? bits(1) : 0, i % 4 == 1 ? bits(1) : 0, i % 4 == 2 ? bits(1) : 0, i % 4 == 3 ? bits(1) : 0});
  push(NV097_SET_FOG_PLANE, {0, 0, bits(1), 0});
  push(NV097_SET_TRANSFORM_CONSTANT_LOAD, {0x3c});
  push(NV097_SET_TRANSFORM_CONSTANT, {0, bits(.5f), bits(1), bits(2), bits(-1), 0, bits(1), bits(2), 0, 0, bits(-1), 0});
  push(NV097_SET_VIEWPORT_OFFSET, {bits(.53125f + kWidth / 2), bits(.53125f + kHeight / 2), 0, 0});
  push(NV097_SET_VIEWPORT_SCALE, {bits(kWidth / 2), bits(-(kHeight / 2.f)), bits(0xffffff), 0});
  push(NV097_SET_CLIP_MIN, {0, bits(0xffffff)});
  push(NV097_SET_TRANSFORM_EXECUTION_MODE, {4});
  for (uint32_t i = 0; i < 8; ++i) {
    push(NV097_SET_WINDOW_CLIP_HORIZONTAL + i * 4, {(kWidth - 1) << 16});
    push(NV097_SET_WINDOW_CLIP_VERTICAL + i * 4, {(kHeight - 1) << 16});
  }
  push(NV097_SET_DEPTH_FUNC, {0x203});
  push(NV097_SET_ALPHA_FUNC, {0x207});
  push(NV097_SET_BLEND_FUNC_SFACTOR, {1});
  push(NV097_SET_DEPTH_MASK, {1});
  push(NV097_SET_SHADE_MODEL, {0x1d01});
  push(NV097_SET_COLOR_MASK, {0x01010101});
  push(NV097_SET_STENCIL_OP_FAIL, {0x1e00, 0x1e00, 0x1e00});
  push(NV097_SET_STENCIL_FUNC, {0x207, 0, 0xffffffff});
  push(NV097_SET_STENCIL_MASK, {0xffffffff});
  push(NV097_SET_BLEND_EQUATION, {0x8006});
  push(NV20_TCL_PRIMITIVE_3D_SWATHWIDTH, {4});
  push(NV097_SET_FRONT_POLYGON_MODE, {0x1b02, 0x1b02});
  push(NV097_SET_FRONT_FACE, {0x900});
  push(NV097_SET_CULL_FACE_ENABLE, {1});
  push(NV097_SET_CULL_FACE, {0x405});
  push(NV20_TCL_PRIMITIVE_3D_MULTISAMPLE, {0xffff0001});
  push(NV097_SET_LINE_WIDTH, {8});
  push(NV097_SET_DEPTH_TEST_ENABLE, {1});
  push(NV097_SET_STENCIL_TEST_ENABLE, {1});
  push(NV097_SET_CONTEXT_DMA_ZETA, {10});
  back = 1;
  pb_target_back_buffer();
  return 0;
}

// The runner's side

int golden_start(const golden_host *with, const char *resource_directory, const char *output_directory) {
  host = *with;
  resources = resource_directory;
  output = output_directory;
  SDL_SetHint(SDL_HINT_VIDEODRIVER, "dummy");
  IMG_Init(IMG_INIT_PNG);
  return pb_init();
}
