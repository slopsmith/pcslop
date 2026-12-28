#pragma once
#include <cstdint>
#include <vector>
namespace fpng {
bool fpng_encode_image_to_memory(const void *pixels, uint32_t w, uint32_t h, uint32_t channels, std::vector<uint8_t> &out, uint32_t flags = 0);
}
