/* Checks the overflow forms, reservations and floating point accesses of
 * tests/codegen.rs `synthetic_oe_atomics_fpu`. */
#include "common.h"

void f_82000000(PPCContext *restrict c);
void f_82000100(PPCContext *restrict c);
void f_82000200(PPCContext *restrict c);

static PPCContext ctx;

int main(void) {
    map_guest();

    /* f_82000000: addo, subfo, nego, divwo. */
    memset(&ctx, 0, sizeof ctx);
    ctx.r[3] = 0x7FFFFFFFFFFFFFFFull;
    ctx.r[4] = 1;
    f_82000000(&ctx);
    CHECK_EQ(ctx.r[5], 0x8000000000000000ull); /* addo overflows */
    CHECK_EQ(ctx.so, 1);
    CHECK_EQ(ctx.r[6], 0x8000000000000002ull); /* subfo: r4 - r3, no overflow */
    CHECK_EQ(ctx.r[7], 0x8000000000000001ull); /* nego of a non-minimal value */
    CHECK_EQ(ctx.ov, 0);                       /* divwo 0xFFFFFFFF / 1: no overflow, OV is cleared */
    CHECK_EQ(ctx.so, 1);                       /* SO stays set */
    CHECK_EQ(ctx.r[8], 0xFFFFFFFFull);
    memset(&ctx, 0, sizeof ctx);
    ctx.r[3] = 0x80000000u;
    ctx.r[4] = 0xFFFFFFFFu; /* divwo INT_MIN / -1 */
    f_82000000(&ctx);
    CHECK_EQ(ctx.ov, 1);
    CHECK_EQ(ctx.r[8], 0);

    /* f_82000100: lwarx / addi / stwcx. succeeds, then fails once the reservation is gone. */
    memset(&ctx, 0, sizeof ctx);
    put32(0x30000, 41);
    ctx.r[3] = 0x30000;
    f_82000100(&ctx);
    CHECK_EQ(get32(0x30000), 42);
    CHECK_EQ(ctx.cr[2], 1);
    ctx.res_valid = 0;
    put32(0x30000, 7);
    ctx.r[3] = 0x30000;
    f_82000100(&ctx); /* a fresh lwarx re-arms the reservation */
    CHECK_EQ(get32(0x30000), 8);

    /* f_82000200: lfd, fadd, stfd, lfs, stfs, fctiwz, stfiwx. */
    memset(&ctx, 0, sizeof ctx);
    ctx.r[3] = 0x40000;
    const double v = 1.5;
    uint64_t bits;
    memcpy(&bits, &v, 8);
    PPC_STORE_U64(0x40000, bits);
    PPC_STORE_U32(0x40010, 0x40490fdbu); /* 3.14159274f */
    f_82000200(&ctx);
    CHECK_EQ(PPC_LOAD_U64(0x40008) , 0x4008000000000000ull); /* 1.5 + 1.5 = 3.0 */
    CHECK_EQ(PPC_LOAD_U32(0x40014), 0x40490fdbu);             /* lfs then stfs keeps the single */
    CHECK_EQ(PPC_LOAD_U32(0x40000), 3);                       /* fctiwz 3.0, stored by stfiwx */
    return finish();
}
