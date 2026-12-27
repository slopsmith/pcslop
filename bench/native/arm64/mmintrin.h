/* The MMX intrinsics bench/xp/blit.c uses, on NEON's 64-bit vectors. */
#include <arm_neon.h>
#include <string.h>

typedef int64x1_t __m64 __attribute__((may_alias));
#define S16(v) vreinterpret_s16_s64(v)
#define S32(v) vreinterpret_s32_s64(v)
#define U32(v) vreinterpret_u32_s64(v)
#define U8(v) vreinterpret_u8_s64(v)
static inline __m64 _mm_setzero_si64(void) { return vdup_n_s64(0); }
static inline __m64 _mm_set1_pi16(short v) { return vreinterpret_s64_s16(vdup_n_s16(v)); }
static inline __m64 _mm_set1_pi32(int v) { return vreinterpret_s64_s32(vdup_n_s32(v)); }
static inline __m64 _mm_and_si64(__m64 a, __m64 b) { return vand_s64(a, b); }
static inline __m64 _mm_or_si64(__m64 a, __m64 b) { return vorr_s64(a, b); }
static inline __m64 _mm_add_pi16(__m64 a, __m64 b) { return vreinterpret_s64_s16(vadd_s16(S16(a), S16(b))); }
static inline __m64 _mm_sub_pi16(__m64 a, __m64 b) { return vreinterpret_s64_s16(vsub_s16(S16(a), S16(b))); }
static inline __m64 _mm_sub_pi32(__m64 a, __m64 b) { return vreinterpret_s64_s32(vsub_s32(S32(a), S32(b))); }
static inline __m64 _mm_mullo_pi16(__m64 a, __m64 b) { return vreinterpret_s64_s16(vmul_s16(S16(a), S16(b))); }
static inline __m64 _mm_unpacklo_pi8(__m64 a, __m64 b) { return vreinterpret_s64_u8(vzip1_u8(U8(a), U8(b))); }
static inline __m64 _mm_unpackhi_pi8(__m64 a, __m64 b) { return vreinterpret_s64_u8(vzip2_u8(U8(a), U8(b))); }
static inline __m64 _mm_unpacklo_pi16(__m64 a, __m64 b) { return vreinterpret_s64_s16(vzip1_s16(S16(a), S16(b))); }
static inline __m64 _mm_unpacklo_pi32(__m64 a, __m64 b) { return vreinterpret_s64_s32(vzip1_s32(S32(a), S32(b))); }
static inline __m64 _mm_packs_pu16(__m64 a, __m64 b) { return vreinterpret_s64_u8(vqmovun_s16(vcombine_s16(S16(a), S16(b)))); }
static inline __m64 _mm_packs_pi32(__m64 a, __m64 b) { return vreinterpret_s64_s16(vqmovn_s32(vcombine_s32(S32(a), S32(b)))); }
#define _mm_srli_si64(a, n) vreinterpret_s64_u64(vshr_n_u64(vreinterpret_u64_s64(a), n))
#define _mm_srli_pi16(a, n) vreinterpret_s64_u16(vshr_n_u16(vreinterpret_u16_s64(a), n))
#define _mm_srli_pi32(a, n) vreinterpret_s64_u32(vshr_n_u32(U32(a), n))
static inline void _mm_empty(void) {}
