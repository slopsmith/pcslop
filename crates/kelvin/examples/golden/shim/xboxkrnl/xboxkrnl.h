// The part of the Xbox kernel and of windows.h that nxdk_pgraph_tests uses,
// for a 64-bit host. Paths of the Xbox's drives go to host directories.
#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>

typedef uint8_t BYTE, UCHAR, BOOLEAN;
typedef uint16_t WORD, USHORT;
typedef uint32_t DWORD, ULONG;
typedef int32_t LONG, NTSTATUS;
typedef int BOOL;
typedef void VOID, *PVOID, *LPVOID, *HANDLE;
typedef const char *LPCSTR;


#define TRUE 1
#define FALSE 0
#define PAGE_READWRITE 0x04
#define PAGE_NOCACHE 0x200
#define PAGE_WRITECOMBINE 0x400
#define ERROR_FILE_NOT_FOUND 2
#define ERROR_PATH_NOT_FOUND 3
#define ERROR_ACCESS_DENIED 5
#define ERROR_DISK_FULL 112
#define ERROR_ALREADY_EXISTS 183
#define ERROR_FILENAME_EXCED_RANGE 206

#ifdef __cplusplus
extern "C" {
#endif
void *MmAllocateContiguousMemoryEx(size_t size, size_t low, size_t high, size_t align, uint32_t protect);
void *MmAllocateContiguousMemory(size_t size);
void MmFreeContiguousMemory(void *p);
size_t MmGetPhysicalAddress(void *p);
uint64_t KeQueryPerformanceCounter(void);
uint32_t GetTickCount(void);
void Sleep(uint32_t ms);
int SwitchToThread(void);
void DbgPrint(const char *format, ...);
int CreateDirectory(const char *path, void *security);
uint32_t GetLastError(void);
volatile uint32_t *golden_video_register(uint32_t address);
void *golden_pointer(uint32_t address);
const char *golden_path(const char *path);
#ifdef __cplusplus
}
#endif

#define OutputDebugString(text) DbgPrint("%s", text)
#include <pbkit/outer.h>
#undef VIDEOREG
#define VIDEOREG(address) (*golden_video_register(address))
#define __builtin_ia32_pause() ((void)0)
#define fopen(path, mode) fopen(golden_path(path), mode)
