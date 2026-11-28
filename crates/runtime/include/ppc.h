/* Shared header of all recompiled code: guest context, guest memory access and
 * the runtime entry points (design spec sections 3, 4, 6 and 12). */
#ifndef WATERNOOSE_PPC_H
#define WATERNOOSE_PPC_H

#include <fenv.h>
#include <immintrin.h>
#include <math.h>
#include <stdint.h>
#include <string.h>

/* ---- Guest state (section 3) ------------------------------------------------ */

typedef union __attribute__((aligned(16))) PPCVec {
    __m128 m;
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

#endif
