/* Shared by the C test harnesses: guest memory at GUEST_BASE and runtime stubs. */
#include <stdio.h>
#include <stdlib.h>
#include <sys/mman.h>

#include "ppc.h"

static int failures;

#define CHECK(cond)                                                                      \
    do {                                                                                 \
        if (!(cond)) {                                                                   \
            printf("FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond);                       \
            failures++;                                                                  \
        }                                                                                \
    } while (0)

#define CHECK_EQ(got, want)                                                              \
    do {                                                                                 \
        unsigned long long g_ = (unsigned long long)(got), w_ = (unsigned long long)(want); \
        if (g_ != w_) {                                                                  \
            printf("FAIL %s:%d: %s = %#llx, expected %#llx\n", __FILE__, __LINE__, #got, g_, w_); \
            failures++;                                                                  \
        }                                                                                \
    } while (0)

/* Maps 1 MiB of guest memory at guest address 0 (host GUEST_BASE). */
static void map_guest(void) {
    void *p = mmap((void *)GUEST_BASE, 1 << 20, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    if (p != (void *)GUEST_BASE) {
        perror("mmap guest memory");
        exit(2);
    }
}

__attribute__((unused)) static void put8(uint32_t a, uint8_t v) { *PPC_MEM(a) = v; }
__attribute__((unused)) static void put16(uint32_t a, uint16_t v) { PPC_STORE_U16(a, v); }
__attribute__((unused)) static void put32(uint32_t a, uint32_t v) { PPC_STORE_U32(a, v); }
__attribute__((unused)) static uint32_t get32(uint32_t a) { return PPC_LOAD_U32(a); }

void rt_call_indirect(PPCContext *restrict c, uint32_t addr) {
    (void)c;
    printf("FAIL: unexpected indirect call to %08x\n", addr);
    exit(1);
}
void rt_unimplemented(PPCContext *restrict c, uint32_t addr, uint32_t word) {
    (void)c;
    printf("FAIL: unimplemented instruction %08x at %08x\n", word, addr);
    exit(1);
}
void rt_trap(PPCContext *restrict c, uint32_t addr, uint32_t kind) {
    (void)c; (void)kind;
    printf("FAIL: trap at %08x\n", addr);
    exit(1);
}
void rt_syscall(PPCContext *restrict c, uint32_t addr) { (void)c; (void)addr; exit(1); }
void rt_privileged(PPCContext *restrict c, uint32_t addr, uint32_t insn) { (void)c; (void)addr; (void)insn; exit(1); }
uint64_t rt_mftb(PPCContext *restrict c) { (void)c; return 0; }

static int finish(void) {
    if (failures) {
        printf("%d check(s) failed\n", failures);
        return 1;
    }
    printf("OK\n");
    return 0;
}
