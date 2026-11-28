/* Checks the vector helpers of ppc.h against a scalar model written in guest terms (big-endian
 * element numbering, element 0 first), on random inputs. Run by tests/vmx.rs. */
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>
#include "ppc.h"

void rt_call_indirect(PPCContext *restrict c, uint32_t addr) { (void)c; (void)addr; exit(1); }
void rt_unimplemented(PPCContext *restrict c, uint32_t addr, uint32_t word) { (void)c; (void)addr; (void)word; exit(1); }
void rt_trap(PPCContext *restrict c, uint32_t addr, uint32_t kind) { (void)c; (void)addr; (void)kind; }
void rt_syscall(PPCContext *restrict c, uint32_t addr) { (void)c; (void)addr; }
void rt_privileged(PPCContext *restrict c, uint32_t addr, uint32_t insn) { (void)c; (void)addr; (void)insn; }
uint64_t rt_mftb(PPCContext *restrict c) { (void)c; return 0; }

typedef struct { uint8_t b[16]; } G; /* guest byte i = b[i] */

static G to_g(__m128i r) {
    G g;
    uint8_t h[16];
    memcpy(h, &r, 16);
    for (int i = 0; i < 16; i++) g.b[i] = h[15 - i];
    return g;
}
static __m128i to_r(G g) {
    uint8_t h[16];
    for (int i = 0; i < 16; i++) h[15 - i] = g.b[i];
    __m128i r;
    memcpy(&r, h, 16);
    return r;
}
static uint32_t rd(const G *g, int w, int k) { /* element k of width w bytes, big endian */
    uint32_t v = 0;
    for (int i = 0; i < w; i++) v = v << 8 | g->b[w * k + i];
    return v;
}
static void wr(G *g, int w, int k, uint32_t v) {
    for (int i = w - 1; i >= 0; i--, v >>= 8) g->b[w * k + i] = (uint8_t)v;
}
static int32_t sx(uint32_t v, int w) { return w == 1 ? (int8_t)v : w == 2 ? (int16_t)v : (int32_t)v; }

static uint64_t rng = 88172645463325252ull;
static uint64_t next(void) { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; return rng; }
static G rnd(void) {
    G g;
    /* Mix of fully random and edge values so saturation paths get hit. */
    int mode = (int)(next() % 4);
    for (int i = 0; i < 16; i++) {
        uint8_t v = (uint8_t)next();
        if (mode == 1) v = (next() & 1) ? 0x80 : 0x7f;
        if (mode == 2) v = (next() & 1) ? 0x00 : 0xff;
        g.b[i] = v;
    }
    return g;
}

static int fails;
static const char *cur;
static void check(G got, G want, G a, G b, G c) {
    if (memcmp(&got, &want, 16)) {
        if (fails < 40) {
            printf("FAIL %s\n  a=", cur);
            for (int i = 0; i < 16; i++) printf("%02x", a.b[i]);
            printf(" b=");
            for (int i = 0; i < 16; i++) printf("%02x", b.b[i]);
            printf(" c=");
            for (int i = 0; i < 16; i++) printf("%02x", c.b[i]);
            printf("\n  got ");
            for (int i = 0; i < 16; i++) printf("%02x", got.b[i]);
            printf("\n  want ");
            for (int i = 0; i < 16; i++) printf("%02x", want.b[i]);
            printf("\n");
        }
        fails++;
    }
}

#define N 3000
#define LOOP for (int it = 0; it < N; it++) { G a = rnd(), b = rnd(), c = rnd(); (void)a; (void)b; (void)c;
#define END }
#define BIN(fn, ...) do { cur = #fn; LOOP G want = {{0}}; __VA_ARGS__; check(to_g(fn(to_r(a), to_r(b))), want, a, b, c); END } while (0)
#define TRI(fn, ...) do { cur = #fn; LOOP G want = {{0}}; __VA_ARGS__; check(to_g(fn(to_r(a), to_r(b), to_r(c))), want, a, b, c); END } while (0)
#define UNA(fn, ...) do { cur = #fn; LOOP G want = {{0}}; __VA_ARGS__; check(to_g(fn(to_r(a))), want, a, b, c); END } while (0)

static int64_t clampi(int64_t v, int64_t lo, int64_t hi) { return v < lo ? lo : v > hi ? hi : v; }

int main(void) {
    /* Merge. */
    BIN(ppc_vmrghb, for (int i = 0; i < 8; i++) { want.b[2 * i] = a.b[i]; want.b[2 * i + 1] = b.b[i]; });
    BIN(ppc_vmrglb, for (int i = 0; i < 8; i++) { want.b[2 * i] = a.b[8 + i]; want.b[2 * i + 1] = b.b[8 + i]; });
    BIN(ppc_vmrghh, for (int i = 0; i < 4; i++) { wr(&want, 2, 2 * i, rd(&a, 2, i)); wr(&want, 2, 2 * i + 1, rd(&b, 2, i)); });
    BIN(ppc_vmrglh, for (int i = 0; i < 4; i++) { wr(&want, 2, 2 * i, rd(&a, 2, 4 + i)); wr(&want, 2, 2 * i + 1, rd(&b, 2, 4 + i)); });
    BIN(ppc_vmrghw, for (int i = 0; i < 2; i++) { wr(&want, 4, 2 * i, rd(&a, 4, i)); wr(&want, 4, 2 * i + 1, rd(&b, 4, i)); });
    BIN(ppc_vmrglw, for (int i = 0; i < 2; i++) { wr(&want, 4, 2 * i, rd(&a, 4, 2 + i)); wr(&want, 4, 2 * i + 1, rd(&b, 4, 2 + i)); });
    /* Pack: elements of a then b. */
    BIN(ppc_vpkuhum, for (int i = 0; i < 16; i++) want.b[i] = (i < 8 ? a : b).b[2 * (i & 7) + 1]);
    BIN(ppc_vpkuwum, for (int i = 0; i < 8; i++) wr(&want, 2, i, rd(i < 4 ? &a : &b, 4, i & 3) & 0xFFFF));
    BIN(ppc_vpkshss, for (int i = 0; i < 16; i++) want.b[i] = (uint8_t)clampi(sx(rd(i < 8 ? &a : &b, 2, i & 7), 2), -128, 127));
    BIN(ppc_vpkshus, for (int i = 0; i < 16; i++) want.b[i] = (uint8_t)clampi(sx(rd(i < 8 ? &a : &b, 2, i & 7), 2), 0, 255));
    BIN(ppc_vpkuhus, for (int i = 0; i < 16; i++) want.b[i] = (uint8_t)clampi(rd(i < 8 ? &a : &b, 2, i & 7), 0, 255));
    BIN(ppc_vpkswss, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)clampi(sx(rd(i < 4 ? &a : &b, 4, i & 3), 4), -32768, 32767)));
    BIN(ppc_vpkswus, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)clampi(sx(rd(i < 4 ? &a : &b, 4, i & 3), 4), 0, 65535)));
    BIN(ppc_vpkuwus, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)clampi(rd(i < 4 ? &a : &b, 4, i & 3), 0, 65535)));
    BIN(ppc_vpkpx, for (int i = 0; i < 8; i++) {
        uint32_t w = rd(i < 4 ? &a : &b, 4, i & 3);
        wr(&want, 2, i, (w >> 24 & 1) << 15 | (w >> 19 & 31) << 10 | (w >> 11 & 31) << 5 | (w >> 3 & 31));
    });
    /* Unpack: guest high = elements 0..n/2-1. */
    UNA(ppc_vupkhsb, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)sx(a.b[i], 1)));
    UNA(ppc_vupklsb, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)sx(a.b[8 + i], 1)));
    UNA(ppc_vupkhsh, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint32_t)sx(rd(&a, 2, i), 2)));
    UNA(ppc_vupklsh, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint32_t)sx(rd(&a, 2, 4 + i), 2)));
    UNA(ppc_vupkhpx, for (int i = 0; i < 4; i++) {
        uint32_t h = rd(&a, 2, i);
        wr(&want, 4, i, (h >> 15 ? 0xFF000000u : 0) | (h >> 10 & 31) << 16 | (h >> 5 & 31) << 8 | (h & 31));
    });
    UNA(ppc_vupklpx, for (int i = 0; i < 4; i++) {
        uint32_t h = rd(&a, 2, 4 + i);
        wr(&want, 4, i, (h >> 15 ? 0xFF000000u : 0) | (h >> 10 & 31) << 16 | (h >> 5 & 31) << 8 | (h & 31));
    });
    /* Multiplies of even / odd elements. */
    BIN(ppc_vmulesb, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)(sx(a.b[2 * i], 1) * sx(b.b[2 * i], 1))));
    BIN(ppc_vmulosb, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)(sx(a.b[2 * i + 1], 1) * sx(b.b[2 * i + 1], 1))));
    BIN(ppc_vmuleub, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)(a.b[2 * i] * b.b[2 * i])));
    BIN(ppc_vmuloub, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)(a.b[2 * i + 1] * b.b[2 * i + 1])));
    BIN(ppc_vmulesh, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint32_t)(sx(rd(&a, 2, 2 * i), 2) * sx(rd(&b, 2, 2 * i), 2))));
    BIN(ppc_vmulosh, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint32_t)(sx(rd(&a, 2, 2 * i + 1), 2) * sx(rd(&b, 2, 2 * i + 1), 2))));
    BIN(ppc_vmuleuh, for (int i = 0; i < 4; i++) wr(&want, 4, i, rd(&a, 2, 2 * i) * rd(&b, 2, 2 * i)));
    BIN(ppc_vmulouh, for (int i = 0; i < 4; i++) wr(&want, 4, i, rd(&a, 2, 2 * i + 1) * rd(&b, 2, 2 * i + 1)));
    /* Multiply-sum. */
    TRI(ppc_vmsumubm, for (int i = 0; i < 4; i++) { uint32_t s = rd(&c, 4, i); for (int k = 0; k < 4; k++) s += (uint32_t)a.b[4 * i + k] * b.b[4 * i + k]; wr(&want, 4, i, s); });
    TRI(ppc_vmsummbm, for (int i = 0; i < 4; i++) { uint32_t s = rd(&c, 4, i); for (int k = 0; k < 4; k++) s += (uint32_t)(sx(a.b[4 * i + k], 1) * (int)b.b[4 * i + k]); wr(&want, 4, i, s); });
    TRI(ppc_vmsumuhm, for (int i = 0; i < 4; i++) wr(&want, 4, i, rd(&c, 4, i) + rd(&a, 2, 2 * i) * rd(&b, 2, 2 * i) + rd(&a, 2, 2 * i + 1) * rd(&b, 2, 2 * i + 1)));
    TRI(ppc_vmsumshm, for (int i = 0; i < 4; i++) wr(&want, 4, i, rd(&c, 4, i) + (uint32_t)(sx(rd(&a, 2, 2 * i), 2) * sx(rd(&b, 2, 2 * i), 2)) + (uint32_t)(sx(rd(&a, 2, 2 * i + 1), 2) * sx(rd(&b, 2, 2 * i + 1), 2))));
    TRI(ppc_vmsumshs, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint32_t)clampi((int64_t)sx(rd(&c, 4, i), 4) + (int64_t)sx(rd(&a, 2, 2 * i), 2) * sx(rd(&b, 2, 2 * i), 2) + (int64_t)sx(rd(&a, 2, 2 * i + 1), 2) * sx(rd(&b, 2, 2 * i + 1), 2), INT32_MIN, INT32_MAX)));
    TRI(ppc_vmsumuhs, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint32_t)clampi((int64_t)rd(&c, 4, i) + (int64_t)rd(&a, 2, 2 * i) * rd(&b, 2, 2 * i) + (int64_t)rd(&a, 2, 2 * i + 1) * rd(&b, 2, 2 * i + 1), 0, UINT32_MAX)));
    TRI(ppc_vmhaddshs, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)clampi((sx(rd(&a, 2, i), 2) * sx(rd(&b, 2, i), 2) >> 15) + sx(rd(&c, 2, i), 2), -32768, 32767)));
    TRI(ppc_vmhraddshs, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)clampi(((sx(rd(&a, 2, i), 2) * sx(rd(&b, 2, i), 2) + 0x4000) >> 15) + sx(rd(&c, 2, i), 2), -32768, 32767)));
    TRI(ppc_vmladduhm, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)(rd(&a, 2, i) * rd(&b, 2, i) + rd(&c, 2, i))));
    /* Sums across: vsum4*s add into b; vsum2sws / vsumsws use words 1, 3 / 3 of the result. */
    BIN(ppc_vsum4ubs, for (int i = 0; i < 4; i++) { int64_t s = rd(&b, 4, i); for (int k = 0; k < 4; k++) s += a.b[4 * i + k]; wr(&want, 4, i, (uint32_t)clampi(s, 0, UINT32_MAX)); });
    BIN(ppc_vsum4sbs, for (int i = 0; i < 4; i++) { int64_t s = sx(rd(&b, 4, i), 4); for (int k = 0; k < 4; k++) s += sx(a.b[4 * i + k], 1); wr(&want, 4, i, (uint32_t)clampi(s, INT32_MIN, INT32_MAX)); });
    BIN(ppc_vsum4shs, for (int i = 0; i < 4; i++) { int64_t s = sx(rd(&b, 4, i), 4) + sx(rd(&a, 2, 2 * i), 2) + sx(rd(&a, 2, 2 * i + 1), 2); wr(&want, 4, i, (uint32_t)clampi(s, INT32_MIN, INT32_MAX)); });
    BIN(ppc_vsum2sws, for (int i = 0; i < 2; i++) wr(&want, 4, 2 * i + 1, (uint32_t)clampi((int64_t)sx(rd(&b, 4, 2 * i + 1), 4) + sx(rd(&a, 4, 2 * i), 4) + sx(rd(&a, 4, 2 * i + 1), 4), INT32_MIN, INT32_MAX)));
    BIN(ppc_vsumsws, wr(&want, 4, 3, (uint32_t)clampi((int64_t)sx(rd(&b, 4, 3), 4) + sx(rd(&a, 4, 0), 4) + sx(rd(&a, 4, 1), 4) + sx(rd(&a, 4, 2), 4) + sx(rd(&a, 4, 3), 4), INT32_MIN, INT32_MAX)));
    /* Averages, saturating add / sub, shifts, rotates (spot checks of every width). */
    BIN(ppc_vavgsb, for (int i = 0; i < 16; i++) want.b[i] = (uint8_t)((sx(a.b[i], 1) + sx(b.b[i], 1) + 1) >> 1));
    BIN(ppc_vavgub, for (int i = 0; i < 16; i++) want.b[i] = (uint8_t)((a.b[i] + b.b[i] + 1) >> 1));
    BIN(ppc_vavgsh, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)((sx(rd(&a, 2, i), 2) + sx(rd(&b, 2, i), 2) + 1) >> 1)));
    BIN(ppc_vavguw, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint32_t)(((uint64_t)rd(&a, 4, i) + rd(&b, 4, i) + 1) >> 1)));
    BIN(ppc_vavgsw, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint32_t)(((int64_t)sx(rd(&a, 4, i), 4) + sx(rd(&b, 4, i), 4) + 1) >> 1)));
    BIN(ppc_vaddsbs, for (int i = 0; i < 16; i++) want.b[i] = (uint8_t)clampi(sx(a.b[i], 1) + sx(b.b[i], 1), -128, 127));
    BIN(ppc_vsubsws, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint32_t)clampi((int64_t)sx(rd(&a, 4, i), 4) - sx(rd(&b, 4, i), 4), INT32_MIN, INT32_MAX)));
    BIN(ppc_vadduws, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint32_t)clampi((int64_t)rd(&a, 4, i) + rd(&b, 4, i), 0, UINT32_MAX)));
    BIN(ppc_vsubuhs, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)clampi((int64_t)rd(&a, 2, i) - rd(&b, 2, i), 0, 65535)));
    BIN(ppc_vaddcuw, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint64_t)rd(&a, 4, i) + rd(&b, 4, i) > UINT32_MAX));
    BIN(ppc_vsubcuw, for (int i = 0; i < 4; i++) wr(&want, 4, i, rd(&a, 4, i) >= rd(&b, 4, i)));
    BIN(ppc_vslb, for (int i = 0; i < 16; i++) want.b[i] = (uint8_t)(a.b[i] << (b.b[i] & 7)));
    BIN(ppc_vsrab, for (int i = 0; i < 16; i++) want.b[i] = (uint8_t)(sx(a.b[i], 1) >> (b.b[i] & 7)));
    BIN(ppc_vrlh, for (int i = 0; i < 8; i++) { uint32_t v = rd(&a, 2, i), n = rd(&b, 2, i) & 15; wr(&want, 2, i, (uint16_t)((v << n) | (v >> ((16 - n) & 15)))); });
    BIN(ppc_vsrw, for (int i = 0; i < 4; i++) wr(&want, 4, i, rd(&a, 4, i) >> (rd(&b, 4, i) & 31)));
    BIN(ppc_vsraw, for (int i = 0; i < 4; i++) wr(&want, 4, i, (uint32_t)(sx(rd(&a, 4, i), 4) >> (rd(&b, 4, i) & 31))));
    BIN(ppc_vrlw, for (int i = 0; i < 4; i++) { uint32_t v = rd(&a, 4, i), n = rd(&b, 4, i) & 31; wr(&want, 4, i, n ? (v << n) | (v >> (32 - n)) : v); });
    BIN(ppc_vcmpgtsb, for (int i = 0; i < 16; i++) want.b[i] = sx(a.b[i], 1) > sx(b.b[i], 1) ? 0xFF : 0);
    BIN(ppc_vcmpgtuw, for (int i = 0; i < 4; i++) wr(&want, 4, i, rd(&a, 4, i) > rd(&b, 4, i) ? ~0u : 0));
    BIN(ppc_vmaxsh, for (int i = 0; i < 8; i++) wr(&want, 2, i, (uint16_t)(sx(rd(&a, 2, i), 2) > sx(rd(&b, 2, i), 2) ? rd(&a, 2, i) : rd(&b, 2, i))));
    /* Whole-register shifts and shift-double. */
    cur = "vsl / vsr / vslo / vsro";
    LOOP
        G sh = b;
        for (int i = 0; i < 16; i++) sh.b[i] = (uint8_t)(sh.b[15] & 0x7f); /* all bytes alike, as the architecture asks */
        unsigned n = sh.b[15] & 7, o = sh.b[15] >> 3 & 15;
        unsigned __int128 v = 0;
        for (int i = 0; i < 16; i++) v = v << 8 | a.b[i];
        G w1 = {{0}}, w2 = {{0}}, w3 = {{0}}, w4 = {{0}};
        unsigned __int128 r1 = v << n, r2 = v >> n, r3 = v << (8 * o), r4 = v >> (8 * o);
        for (int i = 15; i >= 0; i--) { w1.b[i] = (uint8_t)r1; r1 >>= 8; w2.b[i] = (uint8_t)r2; r2 >>= 8; w3.b[i] = (uint8_t)r3; r3 >>= 8; w4.b[i] = (uint8_t)r4; r4 >>= 8; }
        check(to_g(ppc_vsl(to_r(a), to_r(sh))), w1, a, sh, c);
        check(to_g(ppc_vsr(to_r(a), to_r(sh))), w2, a, sh, c);
        check(to_g(ppc_vslo(to_r(a), to_r(sh))), w3, a, sh, c);
        check(to_g(ppc_vsro(to_r(a), to_r(sh))), w4, a, sh, c);
    END
    cur = "vsldoi";
    LOOP
        G w1 = {{0}}, w2 = {{0}}, w3 = {{0}}, w4 = {{0}};
        for (int i = 0; i < 16; i++) { w1.b[i] = (i + 1 < 16 ? a.b[i + 1] : b.b[i + 1 - 16]); w2.b[i] = i + 7 < 16 ? a.b[i + 7] : b.b[i + 7 - 16]; w3.b[i] = i + 15 < 16 ? a.b[i + 15] : b.b[i + 15 - 16]; w4.b[i] = i + 8 < 16 ? a.b[i + 8] : b.b[i + 8 - 16]; }
        check(to_g(ppc_vsldoi(to_r(a), to_r(b), 1)), w1, a, b, c);
        check(to_g(ppc_vsldoi(to_r(a), to_r(b), 7)), w2, a, b, c);
        check(to_g(ppc_vsldoi(to_r(a), to_r(b), 15)), w3, a, b, c);
        check(to_g(ppc_vsldoi(to_r(a), to_r(b), 8)), w4, a, b, c);
    END
    /* vperm / vsel. */
    TRI(ppc_vperm, for (int i = 0; i < 16; i++) { int s = c.b[i] & 31; want.b[i] = s < 16 ? a.b[s] : b.b[s - 16]; });
    TRI(ppc_vsel, for (int i = 0; i < 16; i++) want.b[i] = (uint8_t)((a.b[i] & ~c.b[i]) | (b.b[i] & c.b[i])));
    /* Splats and the 128 permutes. */
    cur = "vsplt / vpermwi / vrlimi";
    LOOP
        G s1 = {{0}}, s2 = {{0}}, s3 = {{0}}, p = {{0}}, r = {{0}}, r2 = {{0}};
        for (int i = 0; i < 16; i++) s1.b[i] = a.b[5];
        for (int i = 0; i < 8; i++) wr(&s2, 2, i, rd(&a, 2, 6));
        for (int i = 0; i < 4; i++) wr(&s3, 4, i, rd(&a, 4, 2));
        check(to_g(ppc_vspltb(to_r(a), 5)), s1, a, b, c);
        check(to_g(ppc_vsplth(to_r(a), 6)), s2, a, b, c);
        check(to_g(ppc_vspltw(to_r(a), 2)), s3, a, b, c);
        /* vpermwi128 0x1E = 0,1,3,2: x <- word 0, y <- 1, z <- 3, w <- 2. */
        wr(&p, 4, 0, rd(&a, 4, 0)); wr(&p, 4, 1, rd(&a, 4, 1)); wr(&p, 4, 2, rd(&a, 4, 3)); wr(&p, 4, 3, rd(&a, 4, 2));
        check(to_g(ppc_vpermwi(to_r(a), 0x1E)), p, a, b, c);
        /* vrlimi128 d, b, mask 0b1010 (words 0 and 2 taken), rotate 3: rotated[k] = b[(k + 3) & 3]. */
        for (int k = 0; k < 4; k++) wr(&r, 4, k, (0xA >> (3 - k)) & 1 ? rd(&b, 4, (k + 3) & 3) : rd(&a, 4, k));
        check(to_g(ppc_vrlimi(to_r(a), to_r(b), 0xA, 3)), r, a, b, c);
        for (int k = 0; k < 4; k++) wr(&r2, 4, k, (0x7 >> (3 - k)) & 1 ? rd(&b, 4, (k + 1) & 3) : rd(&a, 4, k));
        check(to_g(ppc_vrlimi(to_r(a), to_r(b), 0x7, 1)), r2, a, b, c);
    END
    /* Memory: lvx / lvlx / lvrx / lvsl / lvsr / stvx / stvlx / stvrx / element stores. */
    if (mmap((void *)(GUEST_BASE + 0x10000000ull), 0x1000, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0) == MAP_FAILED) return 2;
    cur = "memory";
    LOOP
        uint32_t ea = 0x10000020u + (uint32_t)(next() % 64), sh = ea & 15, al = ea & ~15u;
        for (int i = 0; i < 128; i++) PPC_STORE_U8(0x10000000u + i, (uint8_t)next());
        G m, lx = {{0}}, rx = {{0}}, sl, sr;
        for (int i = 0; i < 16; i++) {
            m.b[i] = PPC_LOAD_U8(al + i);
            sl.b[i] = (uint8_t)(sh + i);
            sr.b[i] = (uint8_t)(16 - sh + i);
            if (sh + i < 16) lx.b[i] = PPC_LOAD_U8(al + sh + i);
            if (i >= (int)(16 - sh)) rx.b[i] = PPC_LOAD_U8(al + i - (16 - sh));
        }
        check(to_g(ppc_lvx(ea)), m, a, b, c);
        check(to_g(ppc_lvlx(ea)), lx, a, b, c);
        check(to_g(ppc_lvrx(ea)), rx, a, b, c);
        check(to_g(ppc_lvsl(ea)), sl, a, b, c);
        check(to_g(ppc_lvsr(ea)), sr, a, b, c);
        /* Stores: compare the 48 bytes around the target with a model. */
        uint8_t model[128], got[128];
        for (int k = 0; k < 7; k++) {
            for (int i = 0; i < 128; i++) PPC_STORE_U8(0x10000000u + i, 0xCC);
            memset(model, 0xCC, sizeof model);
            switch (k) {
            case 0: ppc_stvx(ea, to_r(a)); for (int i = 0; i < 16; i++) model[al - 0x10000000u + i] = a.b[i]; break;
            case 1: ppc_stvlx(ea, to_r(a)); for (uint32_t i = 0; i < 16 - sh; i++) model[ea - 0x10000000u + i] = a.b[i]; break;
            case 2: ppc_stvrx(ea, to_r(a)); for (uint32_t i = 0; i < sh; i++) model[al - 0x10000000u + i] = a.b[16 - sh + i]; break;
            case 3: ppc_stvebx(ea, to_r(a)); model[ea - 0x10000000u] = a.b[sh]; break;
            case 4: ppc_stvehx(ea, to_r(a)); for (int i = 0; i < 2; i++) model[(ea & ~1u) - 0x10000000u + i] = a.b[(sh & ~1u) + i]; break;
            case 5: ppc_stvewx(ea, to_r(a)); for (int i = 0; i < 4; i++) model[(ea & ~3u) - 0x10000000u + i] = a.b[(sh & ~3u) + i]; break;
            default: continue;
            }
            for (int i = 0; i < 128; i++) got[i] = PPC_LOAD_U8(0x10000000u + i);
            if (memcmp(got, model, sizeof model)) { if (fails < 40) printf("FAIL store %d ea=%x\n", k, ea); fails++; }
        }
    END
    printf(fails ? "FAILED %d\n" : "OK\n", fails);
    return fails != 0;
}
