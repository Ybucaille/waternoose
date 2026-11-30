/* Shared header of all recompiled code: guest context, guest memory access and
 * the runtime entry points (design spec sections 3, 4, 6 and 12). */
#ifndef WATERNOOSE_PPC_H
#define WATERNOOSE_PPC_H

#include <fenv.h>
#include <immintrin.h>
#include <math.h>
#include <setjmp.h>
#include <stdint.h>
#include <string.h>

/* ---- Guest state (section 3) ------------------------------------------------ */

typedef union __attribute__((aligned(16))) PPCVec {
    __m128 m;
    __m128i i;
    uint8_t u8[16];
    uint16_t u16[8];
    uint32_t u32[4];
    uint64_t u64[2];
    float f32[4];
    double f64[2];
} PPCVec;

typedef struct PPCContext {
    uint64_t r[32];
    double f[32];
    PPCVec v[128];
    uint8_t cr[32]; /* one byte per CR bit: field n is cr[4n] = LT, +1 GT, +2 EQ, +3 SO */
    uint8_t ca, ov, so; /* XER */
    uint64_t lr, ctr;
    uint32_t fpscr;
    uint8_t vscr_sat, vscr_nj;
    uint32_t res_addr; /* lwarx / stwcx. reservation */
    uint64_t res_val;  /* raw (big-endian) memory contents seen by the load */
    uint8_t res_valid;
    uint64_t msr;
} PPCContext;

typedef void PPCFunc(PPCContext *restrict c);

/* ---- Guest memory (section 4) ----------------------------------------------- */

#define GUEST_BASE 0x100000000ull
#define PPC_MEM(ea) ((uint8_t *)(GUEST_BASE + (uint64_t)(uint32_t)(ea)))

typedef uint16_t __attribute__((aligned(1))) ppc_u16u;
typedef uint32_t __attribute__((aligned(1))) ppc_u32u;
typedef uint64_t __attribute__((aligned(1))) ppc_u64u;

/* Big-endian guest memory: loads and stores byte-swap, the _LE variants do not
 * (lhbrx, lwbrx, stwbrx...). Accesses are volatile: other threads may write. */
#define PPC_LOAD_U8(ea) (*(volatile uint8_t *)PPC_MEM(ea))
#define PPC_LOAD_U16(ea) __builtin_bswap16(*(volatile ppc_u16u *)PPC_MEM(ea))
#define PPC_LOAD_U32(ea) __builtin_bswap32(*(volatile ppc_u32u *)PPC_MEM(ea))
#define PPC_LOAD_U64(ea) __builtin_bswap64(*(volatile ppc_u64u *)PPC_MEM(ea))
#define PPC_LOAD_U16_LE(ea) (*(volatile ppc_u16u *)PPC_MEM(ea))
#define PPC_LOAD_U32_LE(ea) (*(volatile ppc_u32u *)PPC_MEM(ea))
#define PPC_LOAD_U64_LE(ea) (*(volatile ppc_u64u *)PPC_MEM(ea))

#define PPC_STORE_U8(ea, v) (*(volatile uint8_t *)PPC_MEM(ea) = (uint8_t)(v))
#define PPC_STORE_U16(ea, v) (*(volatile ppc_u16u *)PPC_MEM(ea) = __builtin_bswap16((uint16_t)(v)))
#define PPC_STORE_U32(ea, v) (*(volatile ppc_u32u *)PPC_MEM(ea) = __builtin_bswap32((uint32_t)(v)))
#define PPC_STORE_U64(ea, v) (*(volatile ppc_u64u *)PPC_MEM(ea) = __builtin_bswap64((uint64_t)(v)))
#define PPC_STORE_U16_LE(ea, v) (*(volatile ppc_u16u *)PPC_MEM(ea) = (uint16_t)(v))
#define PPC_STORE_U32_LE(ea, v) (*(volatile ppc_u32u *)PPC_MEM(ea) = (uint32_t)(v))
#define PPC_STORE_U64_LE(ea, v) (*(volatile ppc_u64u *)PPC_MEM(ea) = (uint64_t)(v))

/* dcbz / dcbz128: zero `size` bytes at the aligned block containing ea. */
static inline void ppc_dcbz(uint64_t ea, uint32_t size) {
    memset(PPC_MEM((uint32_t)ea & ~(size - 1)), 0, size);
}

/* ---- Runtime entry points (sections 6 and 12), implemented by the runtime ---- */

/* Calls the recompiled function registered at guest address addr, in any loaded module's
 * indirect call table; an empty slot reports the address and aborts (spec section 6). */
void rt_call_indirect(PPCContext *restrict c, uint32_t addr);
/* Called by a generated import thunk when neither a native implementation nor a recompiled export exists. */
__attribute__((noreturn)) void rt_import_missing(PPCContext *restrict c, const char *library, uint32_t ordinal);

/* Per-module tables emitted by the recompiler (`<module>_function_table`, `<module>_import_slots`),
 * both terminated by an all-zero entry. The function table feeds the indirect call table behind
 * rt_call_indirect. An import slot is a guest word the loader fills: with the guest address of
 * f_<thunk> when `thunk` is not 0 (function import), with a runtime-owned object otherwise. */
typedef struct PPCFuncEntry { uint32_t addr; PPCFunc *fn; } PPCFuncEntry;
typedef struct PPCImportSlot { uint32_t slot, thunk; const char *library; uint32_t ordinal; } PPCImportSlot;

/* Instruction the recompiler does not translate (yet): reports and aborts. */
__attribute__((noreturn)) void rt_unimplemented(PPCContext *restrict c, uint32_t addr, uint32_t word);
/* tw/twi/td/tdi whose condition holds; kind is the raw instruction word. */
void rt_trap(PPCContext *restrict c, uint32_t addr, uint32_t kind);
void rt_syscall(PPCContext *restrict c, uint32_t addr);
/* mfmsr, mtmsr(d) and other privileged instructions. */
void rt_privileged(PPCContext *restrict c, uint32_t addr, uint32_t insn);
/* Time base, 49.875 MHz. */
uint64_t rt_mftb(PPCContext *restrict c);

/* setjmp / longjmp (spec section 13). A call to the CRT's setjmp is expanded in the calling C function
 * (whose frame stays alive while the guest jmp_buf is valid): the guest body fills the guest jmp_buf, then
 * the host _setjmp records the C frame in the host buffer that rt_setjmp_slot returns for the guest
 * jmp_buf address (created on first use, never moved). The CRT's longjmp is replaced by a wrapper that runs
 * the guest body (which restores the guest registers and sets r3) and then rt_longjmp, which resumes the
 * C frame recorded for that guest jmp_buf. */
void *rt_setjmp_slot(uint32_t guest_jmp_buf);
/* The host buffer of an earlier setjmp on that guest jmp_buf, or NULL. */
void *rt_setjmp_find(uint32_t guest_jmp_buf);
__attribute__((noreturn)) void rt_setjmp_missing(uint32_t guest_jmp_buf);
__attribute__((noreturn)) static inline void rt_longjmp(uint32_t guest_jmp_buf) {
    void *b = rt_setjmp_find(guest_jmp_buf);
    if (!b) rt_setjmp_missing(guest_jmp_buf);
    longjmp(*(jmp_buf *)b, 1);
}

/* ---- Instruction helpers ---------------------------------------------------- */

/* CR0 after a record form: LT/GT/EQ from the signed value, SO copied from XER. */
static inline void ppc_cr0(PPCContext *restrict c, int64_t v) {
    c->cr[0] = v < 0;
    c->cr[1] = v > 0;
    c->cr[2] = v == 0;
    c->cr[3] = c->so;
}

static inline void ppc_cmp_s(PPCContext *restrict c, int field, int64_t a, int64_t b) {
    c->cr[field * 4] = a < b;
    c->cr[field * 4 + 1] = a > b;
    c->cr[field * 4 + 2] = a == b;
    c->cr[field * 4 + 3] = c->so;
}

static inline void ppc_cmp_u(PPCContext *restrict c, int field, uint64_t a, uint64_t b) {
    c->cr[field * 4] = a < b;
    c->cr[field * 4 + 1] = a > b;
    c->cr[field * 4 + 2] = a == b;
    c->cr[field * 4 + 3] = c->so;
}

static inline uint32_t ppc_mfcr(const PPCContext *restrict c) {
    uint32_t v = 0;
    for (int i = 0; i < 32; i++) v = (v << 1) | (c->cr[i] & 1);
    return v;
}

/* mtcrf: field i (0 = most significant) is written when bit 7-i of mask is set. */
static inline void ppc_mtcrf(PPCContext *restrict c, uint32_t mask, uint32_t v) {
    for (int f = 0; f < 8; f++) {
        if (mask & (0x80u >> f)) {
            for (int b = 0; b < 4; b++) c->cr[f * 4 + b] = (v >> (31 - (f * 4 + b))) & 1;
        }
    }
}

static inline uint64_t ppc_mfxer(const PPCContext *restrict c) {
    return ((uint64_t)c->so << 31) | ((uint64_t)c->ov << 30) | ((uint64_t)c->ca << 29);
}

static inline void ppc_mtxer(PPCContext *restrict c, uint64_t v) {
    c->so = (v >> 31) & 1;
    c->ov = (v >> 30) & 1;
    c->ca = (v >> 29) & 1;
}

/* Carries are those of the low 32 bits, whatever the width of the result: Xenia's tests and
 * XenonRecomp agree on it (e.g. addic r4,0xFFFFFFFF,1 gives r4 = 0x100000000 with CA = 1). */

/* a + b, carry out in XER.CA. */
static inline uint64_t ppc_addc(PPCContext *restrict c, uint64_t a, uint64_t b) {
    uint64_t t = a + b;
    c->ca = (uint32_t)t < (uint32_t)a;
    return t;
}

/* a + b + XER.CA, carry out in XER.CA. */
static inline uint64_t ppc_adde(PPCContext *restrict c, uint64_t a, uint64_t b) {
    uint8_t ci = c->ca;
    uint64_t k = (uint64_t)(uint32_t)a + (uint32_t)b + ci;
    c->ca = (k >> 32) & 1;
    return a + b + ci;
}

/* b - a, carry set when no borrow (low words: b >= a unsigned). */
static inline uint64_t ppc_subfc(PPCContext *restrict c, uint64_t a, uint64_t b) {
    c->ca = (uint32_t)b >= (uint32_t)a;
    return b - a;
}

/* 32-bit rotate of the low word, result duplicated in both halves (rlw* masks work on 64 bits). */
static inline uint64_t ppc_rotl32(uint64_t v, unsigned n) {
    uint32_t x = (uint32_t)v;
    n &= 31;
    x = n ? (x << n) | (x >> (32 - n)) : x;
    return ((uint64_t)x << 32) | x;
}

static inline uint64_t ppc_rotl64(uint64_t v, unsigned n) {
    n &= 63;
    return n ? (v << n) | (v >> (64 - n)) : v;
}

static inline uint64_t ppc_slw(uint64_t s, uint64_t n) {
    n &= 0x3f;
    return n > 31 ? 0 : (uint64_t)((uint32_t)s << n);
}

static inline uint64_t ppc_srw(uint64_t s, uint64_t n) {
    n &= 0x3f;
    return n > 31 ? 0 : (uint64_t)((uint32_t)s >> n);
}

static inline uint64_t ppc_sraw(PPCContext *restrict c, uint64_t s, uint64_t n) {
    int32_t v = (int32_t)s;
    n &= 0x3f;
    if (n > 31) {
        c->ca = v < 0;
        return (uint64_t)(int64_t)(v >> 31);
    }
    c->ca = v < 0 && n && (v & (int32_t)((1u << n) - 1)) != 0;
    return (uint64_t)(int64_t)(v >> n);
}

static inline uint64_t ppc_sld(uint64_t s, uint64_t n) {
    n &= 0x7f;
    return n > 63 ? 0 : s << n;
}

static inline uint64_t ppc_srd(uint64_t s, uint64_t n) {
    n &= 0x7f;
    return n > 63 ? 0 : s >> n;
}

static inline uint64_t ppc_srad(PPCContext *restrict c, uint64_t s, uint64_t n) {
    int64_t v = (int64_t)s;
    n &= 0x7f;
    if (n > 63) {
        c->ca = v < 0;
        return (uint64_t)(v >> 63);
    }
    c->ca = v < 0 && n && (v & (int64_t)((1ull << n) - 1)) != 0;
    return (uint64_t)(v >> n);
}

/* Division by zero and INT_MIN / -1 leave the result undefined: 0 here. */
static inline uint64_t ppc_divw(uint64_t a, uint64_t b) {
    int32_t x = (int32_t)a, y = (int32_t)b;
    return (y == 0 || (x == INT32_MIN && y == -1)) ? 0 : (uint64_t)(uint32_t)(x / y);
}

static inline uint64_t ppc_divwu(uint64_t a, uint64_t b) {
    return (uint32_t)b == 0 ? 0 : (uint64_t)((uint32_t)a / (uint32_t)b);
}

static inline uint64_t ppc_divd(uint64_t a, uint64_t b) {
    int64_t x = (int64_t)a, y = (int64_t)b;
    return (y == 0 || (x == INT64_MIN && y == -1)) ? 0 : (uint64_t)(x / y);
}

static inline uint64_t ppc_divdu(uint64_t a, uint64_t b) {
    return b == 0 ? 0 : a / b;
}

/* Trap condition of tw/td: TO bits are <, >, ==, <u, >u from the most significant. */
static inline int ppc_trap_cond(int to, int64_t sa, int64_t sb, uint64_t ua, uint64_t ub) {
    return ((to & 16) && sa < sb) || ((to & 8) && sa > sb) || ((to & 4) && sa == sb) ||
           ((to & 2) && ua < ub) || ((to & 1) && ua > ub);
}

/* ---- Atomics (section 8) ---------------------------------------------------- */

/* lwarx / ldarx record the address and the raw memory value; stwcx. / stdcx. succeed when
 * the memory still holds it (compare-exchange, ABA tolerant) and set cr0.eq accordingly. */
static inline uint64_t ppc_lwarx(PPCContext *restrict c, uint32_t ea) {
    uint32_t raw = *(volatile uint32_t *)PPC_MEM(ea);
    c->res_addr = ea;
    c->res_val = raw;
    c->res_valid = 1;
    return __builtin_bswap32(raw);
}

static inline uint64_t ppc_ldarx(PPCContext *restrict c, uint32_t ea) {
    uint64_t raw = *(volatile uint64_t *)PPC_MEM(ea);
    c->res_addr = ea;
    c->res_val = raw;
    c->res_valid = 1;
    return __builtin_bswap64(raw);
}

static inline void ppc_stcx_cr0(PPCContext *restrict c, int ok) {
    c->res_valid = 0;
    c->cr[0] = 0;
    c->cr[1] = 0;
    c->cr[2] = ok;
    c->cr[3] = c->so;
}

static inline void ppc_stwcx(PPCContext *restrict c, uint32_t ea, uint32_t v) {
    uint32_t expect = (uint32_t)c->res_val;
    int ok = c->res_valid && c->res_addr == ea &&
             __atomic_compare_exchange_n((uint32_t *)PPC_MEM(ea), &expect, __builtin_bswap32(v), 0,
                                         __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);
    ppc_stcx_cr0(c, ok);
}

static inline void ppc_stdcx(PPCContext *restrict c, uint32_t ea, uint64_t v) {
    uint64_t expect = c->res_val;
    int ok = c->res_valid && c->res_addr == ea &&
             __atomic_compare_exchange_n((uint64_t *)PPC_MEM(ea), &expect, __builtin_bswap64(v), 0,
                                         __ATOMIC_SEQ_CST, __ATOMIC_SEQ_CST);
    ppc_stcx_cr0(c, ok);
}

/* mcrxr: cr field = XER[SO, OV, CA, 0], then those XER bits are cleared. */
static inline void ppc_mcrxr(PPCContext *restrict c, int field) {
    c->cr[field * 4] = c->so;
    c->cr[field * 4 + 1] = c->ov;
    c->cr[field * 4 + 2] = c->ca;
    c->cr[field * 4 + 3] = 0;
    c->so = c->ov = c->ca = 0;
}

/* ---- Floating point (section 7) ---------------------------------------------- */

static inline uint64_t ppc_fbits(double d) {
    uint64_t u;
    memcpy(&u, &d, 8);
    return u;
}

static inline double ppc_fd(uint64_t u) {
    double d;
    memcpy(&d, &u, 8);
    return d;
}

/* Rounds to single precision, keeping the double representation. */
static inline double ppc_fs(double d) { return (double)(float)d; }

static inline double ppc_ldfs(uint32_t u) {
    float f;
    memcpy(&f, &u, 4);
    return (double)f;
}

static inline uint32_t ppc_stfs(double d) {
    float f = (float)d;
    uint32_t u;
    memcpy(&u, &f, 4);
    return u;
}

/* fctid(z) of an already rounded value: saturates, NaN gives the most negative value. */
static inline uint64_t ppc_fctid_sat(double r) {
    if (r != r) return 0x8000000000000000ull;
    if (r >= 9223372036854775808.0) return 0x7fffffffffffffffull;
    if (r < -9223372036854775808.0) return 0x8000000000000000ull;
    return (uint64_t)(int64_t)r;
}

/* fctiw(z): the 32-bit result sign-extended (Xenia's convention; the upper word is undefined). */
static inline uint64_t ppc_fctiw_sat(double r) {
    if (r != r) return (uint64_t)(int64_t)INT32_MIN;
    if (r >= 2147483648.0) return 0x7fffffffull;
    if (r < -2147483648.0) return (uint64_t)(int64_t)INT32_MIN;
    return (uint64_t)(int64_t)(int32_t)r;
}

/* fcmpu / fcmpo: the unordered bit lives in the SO slot of the field. */
static inline void ppc_fcmp(PPCContext *restrict c, int field, double a, double b) {
    c->cr[field * 4] = a < b;
    c->cr[field * 4 + 1] = a > b;
    c->cr[field * 4 + 2] = a == b;
    c->cr[field * 4 + 3] = a != a || b != b;
}

/* Record form of floating point instructions: CR1 = FPSCR[FX, FEX, VX, OX]. */
static inline void ppc_cr1(PPCContext *restrict c) {
    for (int i = 0; i < 4; i++) c->cr[4 + i] = (c->fpscr >> (31 - i)) & 1;
}

/* FPSCR[RN] drives the host rounding mode. Exception and FPRF bits are not tracked. */
static inline void ppc_fpscr_round(PPCContext *restrict c) {
    static const int mode[4] = {FE_TONEAREST, FE_TOWARDZERO, FE_UPWARD, FE_DOWNWARD};
    fesetround(mode[c->fpscr & 3]);
}

/* mtfsf: field i (0 = most significant) is written when bit 7-i of mask is set. */
static inline void ppc_mtfsf(PPCContext *restrict c, uint32_t mask, uint64_t v) {
    for (int f = 0; f < 8; f++) {
        if (mask & (0x80u >> f)) {
            uint32_t m = 0xfu << (28 - 4 * f);
            c->fpscr = (c->fpscr & ~m) | ((uint32_t)v & m);
        }
    }
    ppc_fpscr_round(c);
}

static inline void ppc_mtfsfi(PPCContext *restrict c, int field, uint32_t imm) {
    uint32_t m = 0xfu << (28 - 4 * field);
    c->fpscr = (c->fpscr & ~m) | ((imm << (28 - 4 * field)) & m);
    ppc_fpscr_round(c);
}

/* mtfsb0 / mtfsb1: bit is in IBM numbering (0 = most significant). */
static inline void ppc_mtfsb(PPCContext *restrict c, int bit, int value) {
    uint32_t m = 0x80000000u >> bit;
    c->fpscr = value ? c->fpscr | m : c->fpscr & ~m;
    ppc_fpscr_round(c);
}

static inline void ppc_mcrfs(PPCContext *restrict c, int dst, int src) {
    uint32_t v = (c->fpscr >> (28 - 4 * src)) & 0xf;
    for (int b = 0; b < 4; b++) c->cr[dst * 4 + b] = (v >> (3 - b)) & 1;
    c->fpscr &= ~(0xfu << (28 - 4 * src));
}

/* ---- MXCSR (section 7) -------------------------------------------------------- */

/* VMX always flushes denormals (NJ = 1) and rounds to nearest; the FPU keeps denormals and
 * follows FPSCR[RN]. Generated code tracks which mode is live and calls one of these only on a
 * transition. MXCSR rounding control is PPC RN {nearest, zero, +inf, -inf} -> {0, 3, 2, 1}. */
static inline void ppc_mxcsr_vmx(void) { _mm_setcsr(0x9FC0u); }
static inline void ppc_mxcsr_fpu(const PPCContext *restrict c) {
    static const unsigned rc[4] = {0u << 13, 3u << 13, 2u << 13, 1u << 13};
    _mm_setcsr(0x1F80u | rc[c->fpscr & 3]);
}

/* ---- Vectors (section 5) ------------------------------------------------------ */

/* A guest vector is stored fully byte-reversed: guest byte i is host byte 15 - i, so a host
 * __int128 holds the guest value as a big-endian number and element k of an n-lane vector sits
 * in host lane n - 1 - k. Lane-wise operations do not care; the others (merge, pack, splat,
 * permute, ...) translate their indices. Needs -march=x86-64-v2 (SSE4.2) or newer. */

typedef int8_t ppc_vs8 __attribute__((vector_size(16)));
typedef uint8_t ppc_vu8 __attribute__((vector_size(16)));
typedef int16_t ppc_vs16 __attribute__((vector_size(16)));
typedef uint16_t ppc_vu16 __attribute__((vector_size(16)));
typedef int32_t ppc_vs32 __attribute__((vector_size(16)));
typedef uint32_t ppc_vu32 __attribute__((vector_size(16)));
typedef float ppc_vf __attribute__((vector_size(16)));
typedef unsigned __int128 ppc_u128;

/* Whole-vector byte reversal: guest memory order <-> register layout. */
static inline __m128i ppc_vbswap(__m128i v) {
    return _mm_shuffle_epi8(v, _mm_setr_epi8(15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0));
}

/* Host byte j of a result of lvsl and friends is "0, 1, ..., 15" in host order. */
static inline __m128i ppc_viota(void) { return _mm_setr_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15); }

/* lvx / stvx: the address is truncated to 16 bytes. */
static inline __m128i ppc_lvx(uint32_t ea) { return ppc_vbswap(_mm_load_si128((const __m128i *)PPC_MEM(ea & ~15u))); }
static inline void ppc_stvx(uint32_t ea, __m128i v) { _mm_store_si128((__m128i *)PPC_MEM(ea & ~15u), ppc_vbswap(v)); }

/* lvlx: the bytes from ea to the end of its quadword, left aligned, the rest zero. */
static inline __m128i ppc_lvlx(uint32_t ea) {
    __m128i q = _mm_load_si128((const __m128i *)PPC_MEM(ea & ~15u)); /* raw memory order */
    /* result guest byte i = mem[sh + i]; raw memory byte sh + i is host byte (15 - i) of the result
     * after the swap, so shuffle the raw bytes straight into register layout. */
    __m128i m = _mm_setr_epi8(15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0); /* host byte j <- raw byte 15 - j */
    m = _mm_add_epi8(m, _mm_set1_epi8((char)(ea & 15)));       /* ... of raw byte sh + 15 - j */
    m = _mm_or_si128(m, _mm_cmpgt_epi8(m, _mm_set1_epi8(15))); /* past the quadword: zero */
    return _mm_shuffle_epi8(q, m);
}

/* lvrx: the bytes before ea in its quadword, right aligned, the rest zero (nothing when ea is aligned). */
static inline __m128i ppc_lvrx(uint32_t ea) {
    if ((ea & 15) == 0) return _mm_setzero_si128(); /* nothing to the left: no access either */
    __m128i q = _mm_load_si128((const __m128i *)PPC_MEM(ea & ~15u));
    /* result guest byte i (i >= 16 - sh) = mem[i + sh - 16], host byte j = 15 - i takes raw byte j + 16 - sh... */
    __m128i m = _mm_setr_epi8(15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0);
    m = _mm_sub_epi8(m, _mm_set1_epi8((char)(16 - (ea & 15))));
    m = _mm_or_si128(m, _mm_cmplt_epi8(m, _mm_setzero_si128())); /* before the quadword: zero */
    return _mm_shuffle_epi8(q, m);
}

/* stvlx: the leftmost 16 - (ea & 15) bytes go to ea... */
static inline void ppc_stvlx(uint32_t ea, __m128i v) {
    uint8_t b[16];
    memcpy(b, &v, 16);
    for (uint32_t i = 0; i < 16 - (ea & 15); i++) PPC_STORE_U8(ea + i, b[15 - i]);
}

/* stvrx: the rightmost ea & 15 bytes go just before ea. */
static inline void ppc_stvrx(uint32_t ea, __m128i v) {
    uint8_t b[16];
    memcpy(b, &v, 16);
    for (uint32_t i = 0; i < (ea & 15); i++) PPC_STORE_U8(ea - i - 1, b[i]);
}

/* Element stores: element (ea & 15) / size of the guest vector goes to the aligned address. */
static inline void ppc_stvebx(uint32_t ea, __m128i v) {
    uint8_t b[16];
    memcpy(b, &v, 16);
    PPC_STORE_U8(ea, b[15 - (ea & 15)]);
}
static inline void ppc_stvehx(uint32_t ea, __m128i v) {
    uint16_t h[8];
    memcpy(h, &v, 16);
    ea &= ~1u;
    PPC_STORE_U16(ea, h[7 - ((ea & 15) >> 1)]);
}
static inline void ppc_stvewx(uint32_t ea, __m128i v) {
    uint32_t w[4];
    memcpy(w, &v, 16);
    ea &= ~3u;
    PPC_STORE_U32(ea, w[3 - ((ea & 15) >> 2)]);
}

/* lvsl / lvsr: guest byte i = sh + i (lvsl) or 16 - sh + i (lvsr). */
static inline __m128i ppc_lvsl(uint32_t ea) {
    return _mm_sub_epi8(_mm_set1_epi8((char)((ea & 15) + 15)), ppc_viota());
}
static inline __m128i ppc_lvsr(uint32_t ea) {
    return _mm_sub_epi8(_mm_set1_epi8((char)(31 - (ea & 15))), ppc_viota());
}

/* CR6 of a record-form compare: all lanes true -> LT, none -> EQ. */
static inline void ppc_vcr6(PPCContext *restrict c, __m128i mask) {
    int k = _mm_movemask_epi8(mask);
    c->cr[24] = k == 0xFFFF;
    c->cr[25] = 0;
    c->cr[26] = k == 0;
    c->cr[27] = 0;
}

/* vcmpbfp.: EQ when every lane is within bounds (result zero); the result is not a lane mask. */
static inline void ppc_vcr6_bfp(PPCContext *restrict c, __m128i res) {
    c->cr[24] = 0;
    c->cr[25] = 0;
    c->cr[26] = _mm_movemask_epi8(_mm_cmpeq_epi32(res, _mm_setzero_si128())) == 0xFFFF;
    c->cr[27] = 0;
}

#define PPC_VBIN(name, T, expr) \
    static inline __m128i name(__m128i a_, __m128i b_) { T a = (T)a_, b = (T)b_; return (__m128i)(expr); }

PPC_VBIN(ppc_vaddubm, ppc_vu8, a + b)
PPC_VBIN(ppc_vadduhm, ppc_vu16, a + b)
PPC_VBIN(ppc_vadduwm, ppc_vu32, a + b)
PPC_VBIN(ppc_vsububm, ppc_vu8, a - b)
PPC_VBIN(ppc_vsubuhm, ppc_vu16, a - b)
PPC_VBIN(ppc_vsubuwm, ppc_vu32, a - b)
PPC_VBIN(ppc_vaddubs, ppc_vu8, __builtin_elementwise_add_sat(a, b))
PPC_VBIN(ppc_vadduhs, ppc_vu16, __builtin_elementwise_add_sat(a, b))
PPC_VBIN(ppc_vadduws, ppc_vu32, __builtin_elementwise_add_sat(a, b))
PPC_VBIN(ppc_vaddsbs, ppc_vs8, __builtin_elementwise_add_sat(a, b))
PPC_VBIN(ppc_vaddshs, ppc_vs16, __builtin_elementwise_add_sat(a, b))
PPC_VBIN(ppc_vaddsws, ppc_vs32, __builtin_elementwise_add_sat(a, b))
PPC_VBIN(ppc_vsububs, ppc_vu8, __builtin_elementwise_sub_sat(a, b))
PPC_VBIN(ppc_vsubuhs, ppc_vu16, __builtin_elementwise_sub_sat(a, b))
PPC_VBIN(ppc_vsubuws, ppc_vu32, __builtin_elementwise_sub_sat(a, b))
PPC_VBIN(ppc_vsubsbs, ppc_vs8, __builtin_elementwise_sub_sat(a, b))
PPC_VBIN(ppc_vsubshs, ppc_vs16, __builtin_elementwise_sub_sat(a, b))
PPC_VBIN(ppc_vsubsws, ppc_vs32, __builtin_elementwise_sub_sat(a, b))
/* Carry out of the unsigned word add / no borrow of the subtract, as 0 or 1 per word. */
PPC_VBIN(ppc_vaddcuw, ppc_vu32, (a + b < a) & 1)
PPC_VBIN(ppc_vsubcuw, ppc_vu32, (a >= b) & 1)
/* Rounding averages: (a + b + 1) >> 1 without overflow. */
PPC_VBIN(ppc_vavgub, ppc_vu8, (a >> 1) + (b >> 1) + ((a | b) & 1))
PPC_VBIN(ppc_vavguh, ppc_vu16, (a >> 1) + (b >> 1) + ((a | b) & 1))
PPC_VBIN(ppc_vavguw, ppc_vu32, (a >> 1) + (b >> 1) + ((a | b) & 1))
PPC_VBIN(ppc_vavgsb, ppc_vs8, (a >> 1) + (b >> 1) + ((a | b) & 1))
PPC_VBIN(ppc_vavgsh, ppc_vs16, (a >> 1) + (b >> 1) + ((a | b) & 1))
PPC_VBIN(ppc_vavgsw, ppc_vs32, (a >> 1) + (b >> 1) + ((a | b) & 1))
PPC_VBIN(ppc_vmaxub, ppc_vu8, __builtin_elementwise_max(a, b))
PPC_VBIN(ppc_vmaxuh, ppc_vu16, __builtin_elementwise_max(a, b))
PPC_VBIN(ppc_vmaxuw, ppc_vu32, __builtin_elementwise_max(a, b))
PPC_VBIN(ppc_vmaxsb, ppc_vs8, __builtin_elementwise_max(a, b))
PPC_VBIN(ppc_vmaxsh, ppc_vs16, __builtin_elementwise_max(a, b))
PPC_VBIN(ppc_vmaxsw, ppc_vs32, __builtin_elementwise_max(a, b))
PPC_VBIN(ppc_vminub, ppc_vu8, __builtin_elementwise_min(a, b))
PPC_VBIN(ppc_vminuh, ppc_vu16, __builtin_elementwise_min(a, b))
PPC_VBIN(ppc_vminuw, ppc_vu32, __builtin_elementwise_min(a, b))
PPC_VBIN(ppc_vminsb, ppc_vs8, __builtin_elementwise_min(a, b))
PPC_VBIN(ppc_vminsh, ppc_vs16, __builtin_elementwise_min(a, b))
PPC_VBIN(ppc_vminsw, ppc_vs32, __builtin_elementwise_min(a, b))
PPC_VBIN(ppc_vcmpequb, ppc_vu8, a == b)
PPC_VBIN(ppc_vcmpequh, ppc_vu16, a == b)
PPC_VBIN(ppc_vcmpequw, ppc_vu32, a == b)
PPC_VBIN(ppc_vcmpgtub, ppc_vu8, a > b)
PPC_VBIN(ppc_vcmpgtuh, ppc_vu16, a > b)
PPC_VBIN(ppc_vcmpgtuw, ppc_vu32, a > b)
PPC_VBIN(ppc_vcmpgtsb, ppc_vs8, a > b)
PPC_VBIN(ppc_vcmpgtsh, ppc_vs16, a > b)
PPC_VBIN(ppc_vcmpgtsw, ppc_vs32, a > b)
/* Shifts and rotates by the matching element of b (low bits only). */
PPC_VBIN(ppc_vslb, ppc_vu8, a << (b & 7))
PPC_VBIN(ppc_vslh, ppc_vu16, a << (b & 15))
PPC_VBIN(ppc_vslw, ppc_vu32, a << (b & 31))
PPC_VBIN(ppc_vsrb, ppc_vu8, a >> (b & 7))
PPC_VBIN(ppc_vsrh, ppc_vu16, a >> (b & 15))
PPC_VBIN(ppc_vsrw, ppc_vu32, a >> (b & 31))
static inline __m128i ppc_vsrab(__m128i a, __m128i b) { return (__m128i)((ppc_vs8)a >> ((ppc_vs8)b & 7)); }
static inline __m128i ppc_vsrah(__m128i a, __m128i b) { return (__m128i)((ppc_vs16)a >> ((ppc_vs16)b & 15)); }
static inline __m128i ppc_vsraw(__m128i a, __m128i b) { return (__m128i)((ppc_vs32)a >> ((ppc_vs32)b & 31)); }
PPC_VBIN(ppc_vrlb, ppc_vu8, (a << (b & 7)) | (a >> ((8 - (b & 7)) & 7)))
PPC_VBIN(ppc_vrlh, ppc_vu16, (a << (b & 15)) | (a >> ((16 - (b & 15)) & 15)))
PPC_VBIN(ppc_vrlw, ppc_vu32, (a << (b & 31)) | (a >> ((32 - (b & 31)) & 31)))
/* Even / odd multiplies: guest element 2i (even) is host element 2i' + 1. */
static inline __m128i ppc_vmulesb(__m128i a, __m128i b) {
    return (__m128i)(__builtin_convertvector(__builtin_shufflevector((ppc_vs8)a, (ppc_vs8)a, 1, 3, 5, 7, 9, 11, 13, 15), ppc_vs16) *
                     __builtin_convertvector(__builtin_shufflevector((ppc_vs8)b, (ppc_vs8)b, 1, 3, 5, 7, 9, 11, 13, 15), ppc_vs16));
}
static inline __m128i ppc_vmulosb(__m128i a, __m128i b) {
    return (__m128i)(__builtin_convertvector(__builtin_shufflevector((ppc_vs8)a, (ppc_vs8)a, 0, 2, 4, 6, 8, 10, 12, 14), ppc_vs16) *
                     __builtin_convertvector(__builtin_shufflevector((ppc_vs8)b, (ppc_vs8)b, 0, 2, 4, 6, 8, 10, 12, 14), ppc_vs16));
}
static inline __m128i ppc_vmuleub(__m128i a, __m128i b) {
    return (__m128i)(__builtin_convertvector(__builtin_shufflevector((ppc_vu8)a, (ppc_vu8)a, 1, 3, 5, 7, 9, 11, 13, 15), ppc_vu16) *
                     __builtin_convertvector(__builtin_shufflevector((ppc_vu8)b, (ppc_vu8)b, 1, 3, 5, 7, 9, 11, 13, 15), ppc_vu16));
}
static inline __m128i ppc_vmuloub(__m128i a, __m128i b) {
    return (__m128i)(__builtin_convertvector(__builtin_shufflevector((ppc_vu8)a, (ppc_vu8)a, 0, 2, 4, 6, 8, 10, 12, 14), ppc_vu16) *
                     __builtin_convertvector(__builtin_shufflevector((ppc_vu8)b, (ppc_vu8)b, 0, 2, 4, 6, 8, 10, 12, 14), ppc_vu16));
}
static inline __m128i ppc_vmulesh(__m128i a, __m128i b) {
    return (__m128i)(__builtin_convertvector(__builtin_shufflevector((ppc_vs16)a, (ppc_vs16)a, 1, 3, 5, 7), ppc_vs32) *
                     __builtin_convertvector(__builtin_shufflevector((ppc_vs16)b, (ppc_vs16)b, 1, 3, 5, 7), ppc_vs32));
}
static inline __m128i ppc_vmulosh(__m128i a, __m128i b) {
    return (__m128i)(__builtin_convertvector(__builtin_shufflevector((ppc_vs16)a, (ppc_vs16)a, 0, 2, 4, 6), ppc_vs32) *
                     __builtin_convertvector(__builtin_shufflevector((ppc_vs16)b, (ppc_vs16)b, 0, 2, 4, 6), ppc_vs32));
}
static inline __m128i ppc_vmuleuh(__m128i a, __m128i b) {
    return (__m128i)(__builtin_convertvector(__builtin_shufflevector((ppc_vu16)a, (ppc_vu16)a, 1, 3, 5, 7), ppc_vu32) *
                     __builtin_convertvector(__builtin_shufflevector((ppc_vu16)b, (ppc_vu16)b, 1, 3, 5, 7), ppc_vu32));
}
static inline __m128i ppc_vmulouh(__m128i a, __m128i b) {
    return (__m128i)(__builtin_convertvector(__builtin_shufflevector((ppc_vu16)a, (ppc_vu16)a, 0, 2, 4, 6), ppc_vu32) *
                     __builtin_convertvector(__builtin_shufflevector((ppc_vu16)b, (ppc_vu16)b, 0, 2, 4, 6), ppc_vu32));
}

/* Multiply-sum and multiply-add families (lane-symmetric: a word sums its own bytes / halfwords). */
static inline int32_t ppc_sat_s32(int64_t v) { return v > INT32_MAX ? INT32_MAX : v < INT32_MIN ? INT32_MIN : (int32_t)v; }
static inline int16_t ppc_sat_s16(int32_t v) { return v > INT16_MAX ? INT16_MAX : v < INT16_MIN ? INT16_MIN : (int16_t)v; }
static inline int8_t ppc_sat_s8(int32_t v) { return v > INT8_MAX ? INT8_MAX : v < INT8_MIN ? INT8_MIN : (int8_t)v; }
static inline uint32_t ppc_sat_u32(int64_t v) { return v > (int64_t)UINT32_MAX ? UINT32_MAX : v < 0 ? 0 : (uint32_t)v; }

static inline __m128i ppc_vmsumubm(__m128i a_, __m128i b_, __m128i c_) {
    ppc_vu8 a = (ppc_vu8)a_, b = (ppc_vu8)b_;
    ppc_vu32 c = (ppc_vu32)c_, r;
    for (int i = 0; i < 4; i++) {
        uint32_t s = c[i];
        for (int k = 0; k < 4; k++) s += (uint32_t)a[4 * i + k] * b[4 * i + k];
        r[i] = s;
    }
    return (__m128i)r;
}
static inline __m128i ppc_vmsummbm(__m128i a_, __m128i b_, __m128i c_) {
    ppc_vs8 a = (ppc_vs8)a_;
    ppc_vu8 b = (ppc_vu8)b_;
    ppc_vu32 c = (ppc_vu32)c_, r;
    for (int i = 0; i < 4; i++) {
        uint32_t s = c[i];
        for (int k = 0; k < 4; k++) s += (uint32_t)((int32_t)a[4 * i + k] * (int32_t)b[4 * i + k]);
        r[i] = s;
    }
    return (__m128i)r;
}
static inline __m128i ppc_vmsumuhm(__m128i a_, __m128i b_, __m128i c_) {
    ppc_vu16 a = (ppc_vu16)a_, b = (ppc_vu16)b_;
    ppc_vu32 c = (ppc_vu32)c_, r;
    for (int i = 0; i < 4; i++) r[i] = c[i] + (uint32_t)a[2 * i] * b[2 * i] + (uint32_t)a[2 * i + 1] * b[2 * i + 1];
    return (__m128i)r;
}
static inline __m128i ppc_vmsumuhs(__m128i a_, __m128i b_, __m128i c_) {
    ppc_vu16 a = (ppc_vu16)a_, b = (ppc_vu16)b_;
    ppc_vu32 c = (ppc_vu32)c_, r;
    for (int i = 0; i < 4; i++)
        r[i] = ppc_sat_u32((int64_t)c[i] + (int64_t)((uint64_t)a[2 * i] * b[2 * i]) + (int64_t)((uint64_t)a[2 * i + 1] * b[2 * i + 1]));
    return (__m128i)r;
}
static inline __m128i ppc_vmsumshm(__m128i a_, __m128i b_, __m128i c_) {
    ppc_vs16 a = (ppc_vs16)a_, b = (ppc_vs16)b_;
    ppc_vu32 c = (ppc_vu32)c_, r;
    for (int i = 0; i < 4; i++) r[i] = c[i] + (uint32_t)((int32_t)a[2 * i] * b[2 * i]) + (uint32_t)((int32_t)a[2 * i + 1] * b[2 * i + 1]);
    return (__m128i)r;
}
static inline __m128i ppc_vmsumshs(__m128i a_, __m128i b_, __m128i c_) {
    ppc_vs16 a = (ppc_vs16)a_, b = (ppc_vs16)b_;
    ppc_vs32 c = (ppc_vs32)c_, r;
    for (int i = 0; i < 4; i++)
        r[i] = ppc_sat_s32((int64_t)c[i] + (int64_t)a[2 * i] * b[2 * i] + (int64_t)a[2 * i + 1] * b[2 * i + 1]);
    return (__m128i)r;
}
static inline __m128i ppc_vmhaddshs(__m128i a_, __m128i b_, __m128i c_) {
    ppc_vs16 a = (ppc_vs16)a_, b = (ppc_vs16)b_, c = (ppc_vs16)c_, r;
    for (int i = 0; i < 8; i++) r[i] = ppc_sat_s16(((int32_t)a[i] * b[i] >> 15) + c[i]);
    return (__m128i)r;
}
static inline __m128i ppc_vmhraddshs(__m128i a_, __m128i b_, __m128i c_) {
    ppc_vs16 a = (ppc_vs16)a_, b = (ppc_vs16)b_, c = (ppc_vs16)c_, r;
    for (int i = 0; i < 8; i++) r[i] = ppc_sat_s16((((int32_t)a[i] * b[i] + 0x4000) >> 15) + c[i]);
    return (__m128i)r;
}
static inline __m128i ppc_vmladduhm(__m128i a_, __m128i b_, __m128i c_) {
    return (__m128i)((ppc_vu16)a_ * (ppc_vu16)b_ + (ppc_vu16)c_);
}
/* Sums across: vsum4*s adds each word's bytes / halfwords to b's word; vsum2sws and vsumsws work on
 * guest words (host lane 3 - k). */
static inline __m128i ppc_vsum4ubs(__m128i a_, __m128i b_) {
    ppc_vu8 a = (ppc_vu8)a_;
    ppc_vu32 b = (ppc_vu32)b_, r;
    for (int i = 0; i < 4; i++) r[i] = ppc_sat_u32((int64_t)b[i] + a[4 * i] + a[4 * i + 1] + a[4 * i + 2] + a[4 * i + 3]);
    return (__m128i)r;
}
static inline __m128i ppc_vsum4sbs(__m128i a_, __m128i b_) {
    ppc_vs8 a = (ppc_vs8)a_;
    ppc_vs32 b = (ppc_vs32)b_, r;
    for (int i = 0; i < 4; i++) r[i] = ppc_sat_s32((int64_t)b[i] + a[4 * i] + a[4 * i + 1] + a[4 * i + 2] + a[4 * i + 3]);
    return (__m128i)r;
}
static inline __m128i ppc_vsum4shs(__m128i a_, __m128i b_) {
    ppc_vs16 a = (ppc_vs16)a_;
    ppc_vs32 b = (ppc_vs32)b_, r;
    for (int i = 0; i < 4; i++) r[i] = ppc_sat_s32((int64_t)b[i] + a[2 * i] + a[2 * i + 1]);
    return (__m128i)r;
}
static inline __m128i ppc_vsum2sws(__m128i a_, __m128i b_) {
    ppc_vs32 a = (ppc_vs32)a_, b = (ppc_vs32)b_, r = {0, 0, 0, 0};
    r[0] = ppc_sat_s32((int64_t)b[0] + a[0] + a[1]); /* guest word 3 <- words 2, 3 */
    r[2] = ppc_sat_s32((int64_t)b[2] + a[2] + a[3]); /* guest word 1 <- words 0, 1 */
    return (__m128i)r;
}
static inline __m128i ppc_vsumsws(__m128i a_, __m128i b_) {
    ppc_vs32 a = (ppc_vs32)a_, b = (ppc_vs32)b_, r = {0, 0, 0, 0};
    r[0] = ppc_sat_s32((int64_t)b[0] + a[0] + a[1] + a[2] + a[3]); /* guest word 3 */
    return (__m128i)r;
}

/* Merge: guest high / low halves interleaved a0 b0 a1 b1 ... */
static inline __m128i ppc_vmrghb(__m128i a, __m128i b) { return _mm_unpackhi_epi8(b, a); }
static inline __m128i ppc_vmrghh(__m128i a, __m128i b) { return _mm_unpackhi_epi16(b, a); }
static inline __m128i ppc_vmrghw(__m128i a, __m128i b) { return _mm_unpackhi_epi32(b, a); }
static inline __m128i ppc_vmrglb(__m128i a, __m128i b) { return _mm_unpacklo_epi8(b, a); }
static inline __m128i ppc_vmrglh(__m128i a, __m128i b) { return _mm_unpacklo_epi16(b, a); }
static inline __m128i ppc_vmrglw(__m128i a, __m128i b) { return _mm_unpacklo_epi32(b, a); }

/* Pack: the guest result is a's elements then b's, which in host lanes is b's low half, a's high. */
static inline __m128i ppc_vpkuhum(__m128i a, __m128i b) {
    return (__m128i)__builtin_shufflevector((ppc_vu8)b, (ppc_vu8)a, 0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 22, 24, 26, 28, 30);
}
static inline __m128i ppc_vpkuwum(__m128i a, __m128i b) {
    return (__m128i)__builtin_shufflevector((ppc_vu16)b, (ppc_vu16)a, 0, 2, 4, 6, 8, 10, 12, 14);
}
static inline __m128i ppc_vpkshss(__m128i a, __m128i b) { return _mm_packs_epi16(b, a); }
static inline __m128i ppc_vpkshus(__m128i a, __m128i b) { return _mm_packus_epi16(b, a); }
static inline __m128i ppc_vpkswss(__m128i a, __m128i b) { return _mm_packs_epi32(b, a); }
static inline __m128i ppc_vpkswus(__m128i a, __m128i b) { return _mm_packus_epi32(b, a); }
static inline __m128i ppc_vpkuhus(__m128i a, __m128i b) {
    __m128i m = _mm_set1_epi16(255);
    return _mm_packus_epi16(_mm_min_epu16(b, m), _mm_min_epu16(a, m));
}
static inline __m128i ppc_vpkuwus(__m128i a, __m128i b) {
    __m128i m = _mm_set1_epi32(65535);
    return _mm_packus_epi32(_mm_min_epu32(b, m), _mm_min_epu32(a, m));
}
/* 1:8:8:8 pixels to 1:5:5:5. */
static inline __m128i ppc_vpkpx(__m128i a, __m128i b) {
    ppc_vu32 x = (ppc_vu32)a, y = (ppc_vu32)b;
    x = ((x >> 9) & 0xFC00) | ((x >> 6) & 0x3E0) | ((x >> 3) & 0x1F);
    y = ((y >> 9) & 0xFC00) | ((y >> 6) & 0x3E0) | ((y >> 3) & 0x1F);
    return (__m128i)__builtin_shufflevector((ppc_vu16)y, (ppc_vu16)x, 0, 2, 4, 6, 8, 10, 12, 14);
}
/* Unpack: guest "high" is the upper host half. */
static inline __m128i ppc_vupkhsb(__m128i a) { return _mm_cvtepi8_epi16(_mm_srli_si128(a, 8)); }
static inline __m128i ppc_vupklsb(__m128i a) { return _mm_cvtepi8_epi16(a); }
static inline __m128i ppc_vupkhsh(__m128i a) { return _mm_cvtepi16_epi32(_mm_srli_si128(a, 8)); }
static inline __m128i ppc_vupklsh(__m128i a) { return _mm_cvtepi16_epi32(a); }
/* 1:5:5:5 pixels to 8:8:8:8 (the alpha bit becomes 0x00 or 0xFF). */
static inline __m128i ppc_vupkpx_(__m128i h) {
    ppc_vu32 w = (ppc_vu32)_mm_cvtepu16_epi32(h);
    return (__m128i)(((0u - ((w >> 15) & 1)) & 0xFF000000u) | (((w >> 10) & 0x1F) << 16) | (((w >> 5) & 0x1F) << 8) | (w & 0x1F));
}
static inline __m128i ppc_vupkhpx(__m128i a) { return ppc_vupkpx_(_mm_srli_si128(a, 8)); }
static inline __m128i ppc_vupklpx(__m128i a) { return ppc_vupkpx_(a); }

/* vsel: bits of c select b (1) or a (0). */
static inline __m128i ppc_vsel(__m128i a, __m128i b, __m128i c) {
    return _mm_or_si128(_mm_andnot_si128(c, a), _mm_and_si128(c, b));
}

/* vperm: control byte & 31 picks a byte of a || b (guest numbering; host index is 15 - i). */
static inline __m128i ppc_vperm(__m128i a, __m128i b, __m128i c) {
    __m128i x = _mm_and_si128(_mm_xor_si128(c, _mm_set1_epi8(15)), _mm_set1_epi8(31));
    __m128i lo = _mm_and_si128(x, _mm_set1_epi8(15));
    __m128i ma = _mm_or_si128(lo, _mm_and_si128(_mm_slli_epi16(x, 3), _mm_set1_epi8((char)0x80)));
    __m128i mb = _mm_or_si128(lo, _mm_andnot_si128(_mm_slli_epi16(x, 3), _mm_set1_epi8((char)0x80)));
    return _mm_or_si128(_mm_shuffle_epi8(a, ma), _mm_shuffle_epi8(b, mb));
}

/* Whole-register shifts: the host __int128 is the guest value read as a big-endian number. */
static inline __m128i ppc_vsl(__m128i a, __m128i b) { return (__m128i)((ppc_u128)a << (_mm_cvtsi128_si32(b) & 7)); }
static inline __m128i ppc_vsr(__m128i a, __m128i b) { return (__m128i)((ppc_u128)a >> (_mm_cvtsi128_si32(b) & 7)); }
static inline __m128i ppc_vslo(__m128i a, __m128i b) { return (__m128i)((ppc_u128)a << (((_mm_cvtsi128_si32(b) >> 3) & 15) * 8)); }
static inline __m128i ppc_vsro(__m128i a, __m128i b) { return (__m128i)((ppc_u128)a >> (((_mm_cvtsi128_si32(b) >> 3) & 15) * 8)); }
/* vsldoi: (a || b) << (8 * sh), upper 16 bytes; sh is a literal in 1..15 (0 is a plain copy). */
#define ppc_vsldoi(a, b, sh) _mm_alignr_epi8((a), (b), 16 - (sh))

/* Splats (index k in guest numbering, literal). */
#define ppc_vspltb(v, k) _mm_shuffle_epi8((v), _mm_set1_epi8(15 - (k)))
#define ppc_vsplth(v, k) \
    ((__m128i)__builtin_shufflevector((ppc_vu16)(v), (ppc_vu16)(v), 7 - (k), 7 - (k), 7 - (k), 7 - (k), 7 - (k), 7 - (k), 7 - (k), 7 - (k)))
#define ppc_vspltw(v, k) _mm_shuffle_epi32((v), _MM_SHUFFLE(3 - (k), 3 - (k), 3 - (k), 3 - (k)))
/* vpermwi128: guest word x <- vb word (imm >> 6) & 3, y <- (imm >> 4) & 3, z <- (imm >> 2) & 3, w <- imm & 3. */
#define ppc_vpermwi(v, imm) \
    _mm_shuffle_epi32((v), _MM_SHUFFLE(3 - (((imm) >> 6) & 3), 3 - (((imm) >> 4) & 3), 3 - (((imm) >> 2) & 3), 3 - ((imm) & 3)))
/* vrlimi128: rotate b left by z words, then take the guest words selected by the mask bits
 * (bit 3 = word 0 ... bit 0 = word 3) from the rotated value and keep the others of d. */
#define ppc_vrlimi_rot(b, z) \
    _mm_shuffle_epi32((b), (z) == 0 ? _MM_SHUFFLE(3, 2, 1, 0) : (z) == 1 ? _MM_SHUFFLE(2, 1, 0, 3) : (z) == 2 ? _MM_SHUFFLE(1, 0, 3, 2) : _MM_SHUFFLE(0, 3, 2, 1))
#define ppc_vrlimi(d, b, mask, z) \
    ((__m128i)_mm_blend_ps((__m128)(d), (__m128)ppc_vrlimi_rot((b), (z)), (mask) & 15))

/* ---- Vector floating point (section 7): callers run in the VMX MXCSR mode ----- */

#define PPC_VFBIN(name, expr) static inline __m128 name(__m128 a, __m128 b) { return (expr); }
PPC_VFBIN(ppc_vaddfp, _mm_add_ps(a, b))
PPC_VFBIN(ppc_vsubfp, _mm_sub_ps(a, b))
PPC_VFBIN(ppc_vmulfp, _mm_mul_ps(a, b))
PPC_VFBIN(ppc_vmaxfp, _mm_max_ps(a, b))
PPC_VFBIN(ppc_vminfp, _mm_min_ps(a, b))
/* vmaddfp: two roundings (Xenia's test expects the product rounded to single first). */
static inline __m128 ppc_vmaddfp(__m128 a, __m128 b, __m128 c) { return _mm_add_ps(_mm_mul_ps(a, b), c); }
static inline __m128 ppc_vnmsubfp(__m128 a, __m128 b, __m128 c) {
    return _mm_xor_ps(_mm_sub_ps(_mm_mul_ps(a, b), c), _mm_castsi128_ps(_mm_set1_epi32((int)0x80000000u)));
}
/* Dot products broadcast to all lanes; vmsum3fp128 skips the guest w element (host lane 0). */
static inline __m128 ppc_vmsum3fp(__m128 a, __m128 b) { return _mm_dp_ps(a, b, 0xEF); }
static inline __m128 ppc_vmsum4fp(__m128 a, __m128 b) { return _mm_dp_ps(a, b, 0xFF); }
/* Compares give all ones or zero per lane; NaN compares false. */
static inline __m128 ppc_vcmpeqfp(__m128 a, __m128 b) { return _mm_cmpeq_ps(a, b); }
static inline __m128 ppc_vcmpgefp(__m128 a, __m128 b) { return _mm_cmpge_ps(a, b); }
static inline __m128 ppc_vcmpgtfp(__m128 a, __m128 b) { return _mm_cmpgt_ps(a, b); }
/* vcmpbfp: bit 0 = a is above b, bit 1 = a is below -b; NaNs set both (0xC0000000). */
static inline __m128i ppc_vcmpbfp(__m128 a, __m128 b) {
    __m128 nb = _mm_xor_ps(b, _mm_castsi128_ps(_mm_set1_epi32((int)0x80000000u)));
    __m128i hi = _mm_castps_si128(_mm_cmple_ps(a, b)); /* a <= b, false for NaN */
    __m128i lo = _mm_castps_si128(_mm_cmpge_ps(a, nb));
    return _mm_or_si128(_mm_andnot_si128(hi, _mm_set1_epi32((int)0x80000000u)), _mm_andnot_si128(lo, _mm_set1_epi32(0x40000000)));
}
/* Estimates are exact (section 7). */
static inline __m128 ppc_vrefp(__m128 a) { return _mm_div_ps(_mm_set1_ps(1.0f), a); }
static inline __m128 ppc_vrsqrtefp(__m128 a) { return _mm_div_ps(_mm_set1_ps(1.0f), _mm_sqrt_ps(a)); }
static inline __m128 ppc_vexptefp(__m128 a) {
    ppc_vf v = (ppc_vf)a;
    for (int i = 0; i < 4; i++) v[i] = __builtin_exp2f(v[i]);
    return (__m128)v;
}
static inline __m128 ppc_vlogefp(__m128 a) {
    ppc_vf v = (ppc_vf)a;
    for (int i = 0; i < 4; i++) v[i] = __builtin_log2f(v[i]);
    return (__m128)v;
}
static inline __m128 ppc_vrfim(__m128 a) { return _mm_round_ps(a, _MM_FROUND_TO_NEG_INF | _MM_FROUND_NO_EXC); }
static inline __m128 ppc_vrfin(__m128 a) { return _mm_round_ps(a, _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC); }
static inline __m128 ppc_vrfip(__m128 a) { return _mm_round_ps(a, _MM_FROUND_TO_POS_INF | _MM_FROUND_NO_EXC); }
static inline __m128 ppc_vrfiz(__m128 a) { return _mm_round_ps(a, _MM_FROUND_TO_ZERO | _MM_FROUND_NO_EXC); }
/* Integer <-> float with a power of two scale (uimm is a literal 0..31). */
static inline __m128 ppc_vcfsx(__m128i a, int uimm) {
    return _mm_mul_ps(_mm_cvtepi32_ps(a), _mm_set1_ps(__builtin_ldexpf(1.0f, -uimm)));
}
static inline __m128 ppc_vcfux(__m128i a, int uimm) {
    return _mm_mul_ps((__m128)__builtin_convertvector((ppc_vu32)a, ppc_vf), _mm_set1_ps(__builtin_ldexpf(1.0f, -uimm)));
}
/* To integer: scaled, rounded toward zero, saturated; NaN gives 0. */
static inline __m128i ppc_vctsxs(__m128 a, int uimm) {
    ppc_vf v = (ppc_vf)a;
    ppc_vs32 r;
    double k = __builtin_ldexp(1.0, uimm);
    for (int i = 0; i < 4; i++) {
        double d = (double)v[i] * k;
        r[i] = d != d ? 0 : d >= 2147483648.0 ? INT32_MAX : d <= -2147483648.0 ? INT32_MIN : (int32_t)d;
    }
    return (__m128i)r;
}
static inline __m128i ppc_vctuxs(__m128 a, int uimm) {
    ppc_vf v = (ppc_vf)a;
    ppc_vu32 r;
    double k = __builtin_ldexp(1.0, uimm);
    for (int i = 0; i < 4; i++) {
        double d = (double)v[i] * k;
        r[i] = d != d ? 0 : d >= 4294967296.0 ? UINT32_MAX : d <= 0.0 ? 0 : (uint32_t)d;
    }
    return (__m128i)r;
}

/* ---- D3D pack formats (vpkd3d128 / vupkd3d128) -------------------------------- */

/* Packed values live in guest words 2 and 3 (word 3 for the 32-bit formats). Components are
 * floats biased by 3.0 so that their low mantissa bits are the integer: 0x40400000 + n. */
static inline uint32_t ppc_fbits32(float f) { uint32_t u; memcpy(&u, &f, 4); return u; }
static inline float ppc_bitsf32(uint32_t u) { float f; memcpy(&f, &u, 4); return f; }
/* maxps(x, lo) then minps(., hi), with the x86 NaN rule (the second operand wins). */
static inline uint32_t ppc_pkclamp(uint32_t x, uint32_t lo, uint32_t hi) {
    float f = ppc_bitsf32(x), l = ppc_bitsf32(lo), h = ppc_bitsf32(hi);
    f = f > l ? f : l;
    f = f < h ? f : h;
    return ppc_fbits32(f);
}
/* float -> IEEE half, rounding toward zero (what Xenia's vcvtps2ph and fallback do). */
static inline uint32_t ppc_f2h_rz(uint32_t u) {
    uint32_t s = (u >> 16) & 0x8000, e = (u >> 23) & 0xFF, m = u & 0x7FFFFF;
    if (e == 0xFF) return s | 0x7C00 | (m ? 0x200 | (m >> 13) : 0);
    int32_t he = (int32_t)e - 127 + 15;
    if (he >= 31) return s | 0x7BFF;
    if (he <= 0) {
        if (he < -10) return s;
        return s | ((m | 0x800000) >> (14 - he));
    }
    return s | ((uint32_t)he << 10) | (m >> 13);
}
static inline uint32_t ppc_h2f(uint32_t h) {
    uint32_t s = (h & 0x8000) << 16, e = (h >> 10) & 31, m = h & 0x3FF;
    if (e == 31) return s | 0x7F800000 | (m << 13);
    if (e == 0) {
        if (m == 0) return s;
        e = 1;
        while (!(m & 0x400)) { m <<= 1; e--; }
        m &= 0x3FF;
        return s | ((e + 112) << 23) | (m << 13);
    }
    return s | ((e + 112) << 23) | (m << 13);
}

/* d <- b packed as `type`, placed at guest word (3 - shift) (one word) or words (2 - shift, 3 - shift)
 * (two words), the other words of d kept. pack is the "mask" operand (1 word, 2 or 3 words). */
static inline __m128i ppc_vpkd3d(__m128i d_, __m128i b_, int type, int pack, int shift) {
    uint32_t b[4], d[4];  /* guest words: host lane 3 - k */
    uint32_t t[4], r[4];
    memcpy(t, &b_, 16);
    memcpy(r, &d_, 16);
    for (int k = 0; k < 4; k++) { b[k] = t[3 - k]; d[k] = r[3 - k]; }
    uint32_t n2 = 0, n3 = 0;
    switch (type) {
    case 0: {
        uint32_t c[4];
        for (int k = 0; k < 4; k++) c[k] = ppc_pkclamp(b[k], 0x40400000u, 0x404000FFu) & 0xFF;
        n3 = c[3] << 24 | c[0] << 16 | c[1] << 8 | c[2];
        break;
    }
    case 1:
        n3 = (ppc_pkclamp(b[0], 0x403F8001u, 0x40407FFFu) & 0xFFFF) << 16 | (ppc_pkclamp(b[1], 0x403F8001u, 0x40407FFFu) & 0xFFFF);
        break;
    case 4:
        n2 = (ppc_pkclamp(b[0], 0x403F8001u, 0x40407FFFu) & 0xFFFF) << 16 | (ppc_pkclamp(b[1], 0x403F8001u, 0x40407FFFu) & 0xFFFF);
        n3 = (ppc_pkclamp(b[2], 0x403F8001u, 0x40407FFFu) & 0xFFFF) << 16 | (ppc_pkclamp(b[3], 0x403F8001u, 0x40407FFFu) & 0xFFFF);
        break;
    case 2:
        n3 = (ppc_pkclamp(b[0], 0x403FFE01u, 0x404001FFu) & 0x3FF) | (ppc_pkclamp(b[1], 0x403FFE01u, 0x404001FFu) & 0x3FF) << 10 |
             (ppc_pkclamp(b[2], 0x403FFE01u, 0x404001FFu) & 0x3FF) << 20 | (ppc_pkclamp(b[3], 0x40400000u, 0x40400003u) & 3) << 30;
        break;
    case 3:
        n3 = ppc_f2h_rz(b[0]) << 16 | ppc_f2h_rz(b[1]);
        break;
    case 5:
        n2 = ppc_f2h_rz(b[0]) << 16 | ppc_f2h_rz(b[1]);
        n3 = ppc_f2h_rz(b[2]) << 16 | ppc_f2h_rz(b[3]);
        break;
    case 6: { /* 4:20:20:20, w in the top bits of the 64-bit value */
        uint64_t x = ppc_pkclamp(b[0], 0x40380001u, 0x4047FFFFu) & 0xFFFFF, y = ppc_pkclamp(b[1], 0x40380001u, 0x4047FFFFu) & 0xFFFFF,
                 z = ppc_pkclamp(b[2], 0x40380001u, 0x4047FFFFu) & 0xFFFFF, w = ppc_pkclamp(b[3], 0x40400000u, 0x4040000Fu) & 0xF;
        uint64_t n = x | y << 20 | z << 40 | w << 60;
        n2 = (uint32_t)(n >> 32);
        n3 = (uint32_t)n;
        break;
    }
    default:
        return d_;
    }
    if (pack == 1) {
        d[3 - shift] = n3;
    } else if (shift < 3) {
        d[2 - shift] = n2;
        d[3 - shift] = n3;
    } else if (pack == 2) {
        d[0] = n3;
    } else {
        d[3] = n2;
    }
    for (int k = 0; k < 4; k++) r[3 - k] = d[k];
    memcpy(&d_, r, 16);
    return d_;
}

static inline uint32_t ppc_unpk_sext(uint32_t v, int bits) {
    uint32_t m = 1u << (bits - 1);
    return (v ^ m) - m;
}
/* The overflow value (most negative n + 1 biased, i.e. -2^(bits-1)) unpacks to a quiet NaN. */
static inline uint32_t ppc_unpk_biased(uint32_t base, uint32_t n, uint32_t overflow) {
    uint32_t r = base + n;
    return r == overflow ? 0x7FC00000u : r;
}
static inline __m128i ppc_vupkd3d(__m128i b_, int type) {
    uint32_t t[4], r[4], w2, w3;
    memcpy(t, &b_, 16);
    w2 = t[1];
    w3 = t[0];
    switch (type) {
    case 0:
        r[3] = 0x3F800000u | (w3 >> 16 & 0xFF);
        r[2] = 0x3F800000u | (w3 >> 8 & 0xFF);
        r[1] = 0x3F800000u | (w3 & 0xFF);
        r[0] = 0x3F800000u | (w3 >> 24);
        break;
    case 1:
        r[3] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext(w3 >> 16, 16), 0x403F8000u);
        r[2] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext(w3 & 0xFFFF, 16), 0x403F8000u);
        r[1] = 0;
        r[0] = 0x3F800000u;
        break;
    case 4:
        r[3] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext(w2 >> 16, 16), 0x403F8000u);
        r[2] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext(w2 & 0xFFFF, 16), 0x403F8000u);
        r[1] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext(w3 >> 16, 16), 0x403F8000u);
        r[0] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext(w3 & 0xFFFF, 16), 0x403F8000u);
        break;
    case 2:
        r[3] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext(w3 & 0x3FF, 10), 0x403FFE00u);
        r[2] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext(w3 >> 10 & 0x3FF, 10), 0x403FFE00u);
        r[1] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext(w3 >> 20 & 0x3FF, 10), 0x403FFE00u);
        r[0] = 0x3F800000u + (w3 >> 30);
        break;
    case 3:
        r[3] = ppc_h2f(w3 >> 16);
        r[2] = ppc_h2f(w3 & 0xFFFF);
        r[1] = 0;
        r[0] = 0x3F800000u;
        break;
    case 5:
        r[3] = ppc_h2f(w2 >> 16);
        r[2] = ppc_h2f(w2 & 0xFFFF);
        r[1] = ppc_h2f(w3 >> 16);
        r[0] = ppc_h2f(w3 & 0xFFFF);
        break;
    case 6: {
        uint64_t n = (uint64_t)w2 << 32 | w3;
        r[3] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext((uint32_t)(n & 0xFFFFF), 20), 0x40380000u);
        r[2] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext((uint32_t)(n >> 20 & 0xFFFFF), 20), 0x40380000u);
        r[1] = ppc_unpk_biased(0x40400000u, ppc_unpk_sext((uint32_t)(n >> 40 & 0xFFFFF), 20), 0x40380000u);
        r[0] = 0x3F800000u + (uint32_t)(n >> 60);
        break;
    }
    default:
        return b_;
    }
    __m128i out;
    memcpy(&out, r, 16);
    return out;
}

/* mfvscr / mtvscr: VSCR is word 3 of the vector (host lane 0): NJ = bit 16, SAT = bit 0. SAT is not
 * tracked by the saturating instructions; NJ is stored but the host always flushes. */
static inline __m128i ppc_mfvscr(const PPCContext *restrict c) {
    return _mm_cvtsi32_si128((int)((uint32_t)c->vscr_nj << 16 | c->vscr_sat));
}
static inline void ppc_mtvscr(PPCContext *restrict c, __m128i v) {
    uint32_t w = (uint32_t)_mm_cvtsi128_si32(v);
    c->vscr_nj = (w >> 16) & 1;
    c->vscr_sat = w & 1;
}

#endif
