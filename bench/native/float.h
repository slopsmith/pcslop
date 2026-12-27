#include_next <float.h>
#ifndef _MCW_PC
#define _MCW_PC 0x30000
#define _PC_24 0x20000
#define _controlfp(value, mask) 0
#endif
