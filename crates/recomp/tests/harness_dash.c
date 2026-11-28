/* Checks two leaf functions of dash.xex (17559), recompiled alone:
 *   921996f8  wcslen-like: r3 = pointer to a zero-terminated UTF-16BE string,
 *              returns the number of characters (lhz loop, srawi).
 *   922b62e0   16-byte compare: r3 and r4 point to 16 bytes each; returns 0 when
 *              equal, 1 otherwise (byte differences, addic/subfe carry trick).
 * Expected values come from the disassembly (see comments). */
#include "common.h"

void f_921996F8(PPCContext *restrict c);
void f_922B62E0(PPCContext *restrict c);

static PPCContext ctx;

static void wcslen_case(const uint16_t *s, int n, uint64_t want) {
    for (int i = 0; i < n; i++) put16(0x10000 + 2 * i, s[i]);
    memset(&ctx, 0, sizeof ctx);
    ctx.r[3] = 0x10000;
    f_921996F8(&ctx);
    CHECK_EQ(ctx.r[3], want);
    CHECK_EQ(ctx.cr[2], 1); /* cmplwi r10,0 (cr0) left EQ set: the loop ended on the terminator */
}

static uint64_t cmp16(const uint8_t *a, const uint8_t *b) {
    for (int i = 0; i < 16; i++) {
        put8(0x30000 + i, a[i]);
        put8(0x31000 + i, b[i]);
    }
    memset(&ctx, 0, sizeof ctx);
    ctx.r[3] = 0x30000;
    ctx.r[4] = 0x31000;
    f_922B62E0(&ctx);
    return ctx.r[3];
}

int main(void) {
    map_guest();

    /* End pointer minus start, halved, minus 1 (the terminator is scanned too). */
    const uint16_t abc[] = {'a', 'b', 'c', 0};
    wcslen_case(abc, 4, 3);
    const uint16_t empty[] = {0};
    wcslen_case(empty, 1, 0);
    const uint16_t tricky[] = {0x0100, 0x0001, 0xFFFF, 0x8000, 0}; /* low or high byte zero is not a terminator */
    wcslen_case(tricky, 5, 4);

    uint8_t a[16], b[16];
    for (int i = 0; i < 16; i++) a[i] = b[i] = (uint8_t)(i * 17 + 3);
    CHECK_EQ(cmp16(a, b), 0);
    b[15] ^= 0x80;                 /* last byte differs: a - b = -128 */
    CHECK_EQ(cmp16(a, b), 1);
    CHECK_EQ(ctx.r[10], (uint64_t)-128ll);
    CHECK_EQ(ctx.ca, 1);           /* addic r11,r10,-1 carries when r10 != 0; subfe leaves CA = 1 */
    b[15] ^= 0x80;
    a[0] = 5; b[0] = 9;            /* first byte differs: a - b = -4, loop exits at once */
    CHECK_EQ(cmp16(a, b), 1);
    CHECK_EQ(ctx.r[10], (uint64_t)-4ll);
    CHECK_EQ(ctx.r[11], (uint64_t)-4ll + (uint64_t)-1ll);
    a[0] = 9; b[0] = 5;            /* a > b */
    CHECK_EQ(cmp16(a, b), 1);
    CHECK_EQ(ctx.r[10], 4);
    return finish();
}
