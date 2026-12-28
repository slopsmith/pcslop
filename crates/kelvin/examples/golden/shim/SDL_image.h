#pragma once
#include_next <SDL_image.h>
#include <xboxkrnl/xboxkrnl.h>
#define IMG_Load(path) IMG_Load(golden_path(path))
#define IMG_SavePNG(surface, path) IMG_SavePNG(surface, golden_path(path))
