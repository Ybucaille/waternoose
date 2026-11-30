/* setjmp / longjmp: tests/codegen.rs `synthetic_setjmp_longjmp`. main(M) saves r31 = 0x1234 and calls
 * setjmp; the throw clobbers r31 and longjmps with 42; main returns 42 + 1000 with r31 restored. */
#include "common.h"

void f_82000400(PPCContext *restrict c);

static PPCContext ctx;

int main(void) {
    map_guest();
    for (int round = 0; round < 3; round++) {
        memset(&ctx, 0, sizeof ctx);
        ctx.r[1] = 0x8000;
        ctx.lr = 0x1234abcd;
        f_82000400(&ctx);
        CHECK_EQ(ctx.r[3], 1042);   /* setjmp returned the longjmp value 42 */
        CHECK_EQ(ctx.r[31], 0x1234); /* restored from the jmp_buf */
        CHECK_EQ(ctx.r[1], 0x8000);
        CHECK_EQ(ctx.lr, 0x1234abcd); /* main's own return address */
    }
    return finish();
}
