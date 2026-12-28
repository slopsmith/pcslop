// What the runner calls and gives.
#pragma once
#include <stdint.h>

extern "C" {
struct golden_host {
  void *context;
  uint8_t *vram;
  void (*methods)(void *context, uint32_t method, uint32_t fixed, const uint32_t *data, size_t count);
  void (*idle)(void *context);
  void (*dma)(void *context, uint32_t handle, uint32_t base, uint32_t limit);
};
int golden_start(const golden_host *host, const char *resources, const char *output);
// Calls `suite` for every suite's name, and runs those it returns nonzero for.
void golden_run(int (*suite)(void *context, const char *name), const char *test);
}
