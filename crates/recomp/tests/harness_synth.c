/* Checks the two hand-encoded functions of tests/codegen.rs. Expected values
 * are worked out by hand in the comments. */
#include "common.h"

void f_82000000(PPCContext *restrict c);
void f_82000100(PPCContext *restrict c);

static PPCContext ctx;

int main(void) {
    map_guest();

    /* f_82000000: r3 = sum of r4 bytes at r3 (do-while loop on addic.). */
    const uint8_t bytes[4] = {1, 2, 3, 250};
    for (int i = 0; i < 4; i++) put8(0x10000 + i, bytes[i]);
    memset(&ctx, 0, sizeof ctx);
    ctx.r[3] = 0x10000;
    ctx.r[4] = 4;
    f_82000000(&ctx);
    CHECK_EQ(ctx.r[3], 256);       /* 1 + 2 + 3 + 250 */
    CHECK_EQ(ctx.r[4], 0);
    CHECK_EQ(ctx.cr[0], 0);        /* LT */
    CHECK_EQ(ctx.cr[1], 0);        /* GT */
    CHECK_EQ(ctx.cr[2], 1);        /* EQ: the counter reached zero */
    CHECK_EQ(ctx.ca, 1);           /* 1 + (-1) carries */
    memset(&ctx, 0, sizeof ctx);
    ctx.r[3] = 0x10003;
    ctx.r[4] = 1;
    f_82000000(&ctx);
    CHECK_EQ(ctx.r[3], 250);

    /* f_82000100: ALU mix, results stored as words at r3+0, +4, ... */
    memset(&ctx, 0, sizeof ctx);
    ctx.r[3] = 0x20000;
    ctx.r[4] = 0x80000003u;
    ctx.r[5] = 5;
    f_82000100(&ctx);
    CHECK_EQ(get32(0x20000), 0x30);        /* rlwinm r6,r4,4,0,27: rotl(0x80000003,4)=0x38, & 0xFFFFFFF0 */
    CHECK_EQ(get32(0x20004), 0xC0000001u); /* srawi r7,r4,1: floor(-2147483645 / 2) */
    CHECK_EQ(get32(0x20008), 6);           /* addze r8,r5 with CA = 1 from srawi */
    CHECK_EQ(get32(0x2000C), 0x8000000Fu); /* mullw: 0x80000003 * 5 = 0x2_8000000F */
    CHECK_EQ(get32(0x20010), 2);           /* mulhwu: high word of 0x2_8000000F */
    CHECK_EQ(get32(0x20014), 0x1999999Au); /* divwu: 2147483651 / 5 */
    CHECK_EQ(get32(0x20018), 29);          /* cntlzw 5 */
    CHECK_EQ(get32(0x2001C), 0x7FFFFFF8u); /* nor: ~0x80000007 */
    CHECK_EQ(get32(0x20020), 0x48);        /* cmpw cr7: LT (0x8); cmplw cr6: GT (0x40) */
    CHECK_EQ(get32(0x20024), 0x03000080u); /* stwbrx stores 0x80000003 byte-reversed */
    CHECK_EQ(get32(0x20028), 8);           /* rldicl r17,r4,36,60: rotl64(0x80000003,36) = 0x3000000008, & 0xF */
    CHECK_EQ(ctx.r[15], 0x48);
    return finish();
}
