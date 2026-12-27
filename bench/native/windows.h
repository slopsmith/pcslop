/* The few Win32 calls bench/xp/bench.c and xform.c make in the CPU tests, for
   the native build of scripts/bench-native. The tests of XP itself do nothing. */
#ifndef NATIVE_WINDOWS_H
#define NATIVE_WINDOWS_H
#include <stdint.h>
#include <stdlib.h>
#include <time.h>

typedef unsigned DWORD;
typedef void *HANDLE, *LPVOID;
typedef intptr_t INT_PTR;
typedef struct { long long QuadPart; } LARGE_INTEGER;
typedef struct { int cb; } STARTUPINFOA;
typedef struct { HANDLE hProcess, hThread; } PROCESS_INFORMATION;
#define WINAPI
#define MAX_PATH 260
#define INFINITE 0
#define FALSE 0
enum { MEM_COMMIT, MEM_RELEASE, PAGE_READWRITE, GENERIC_WRITE, CREATE_ALWAYS, FILE_ATTRIBUTE_TEMPORARY, CREATE_NO_WINDOW };

static inline int QueryPerformanceFrequency(LARGE_INTEGER *f) { f->QuadPart = 1000000000; return 1; }
static inline int QueryPerformanceCounter(LARGE_INTEGER *t) { t->QuadPart = clock_gettime_nsec_np(CLOCK_UPTIME_RAW); return 1; }
static inline DWORD GetTickCount(void) { return clock_gettime_nsec_np(CLOCK_UPTIME_RAW) / 1000000; }
static inline void *VirtualAlloc(void *at, size_t n, int type, int protect) { (void)at, (void)type, (void)protect; return calloc(1, n); }
static inline int VirtualFree(void *p, size_t n, int type) { (void)n, (void)type; free(p); return 1; }

#define SwitchToThread() 0
#define GetTempPathA(n, p) (void)((p)[0] = 0)
#define CreateFileA(...) 0
#define WriteFile(...) 0
#define CloseHandle(h) (void)(h)
#define DeleteFileA(p) (void)(p)
#define WaitForSingleObject(h, t) (void)(h)
#define SetEvent(h) (void)(h)
#define CreateEvent(...) 0
#define CreateThread(a, b, f, ...) ((void)(f), (HANDLE)0)
#define CreateProcessA(...) 0
#endif
