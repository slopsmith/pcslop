#include <Hypervisor/Hypervisor.h>
#include <mach/mach_time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>

#define CHECK(x) do { hv_return_t r_ = (x); if (r_ != HV_SUCCESS) { fprintf(stderr, "%s:%d %s = 0x%x\n", __FILE__, __LINE__, #x, r_); exit(1); } } while (0)

#define MB (1ull << 20)
#define MEM_SIZE (192 * MB)
#define TABLES (16 * MB)
#define CHASE (32 * MB)
#define CHASE_SIZE (128 * MB)
#define CODE_IPA 0x0ull
#define DATA_IPA 0x100000ull

/* The runtime lives where x86-64 has no canonical address. */
#define RUNTIME 0xffff000000000000ull
#define CODE (RUNTIME + CODE_IPA)
#define STATE (RUNTIME + DATA_IPA)
#define HIGH 0xffff800000000000ull
#define LOW 0x00007fff00000000ull
#define LOW32 0x40000000ull

#define PAGE (3ull | 3 << 8 | 1 << 10)
#define NG (1ull << 11)
#define EL0 (1ull << 6)
#define RO (1ull << 7)
#define PXN (1ull << 53)
#define UXN (1ull << 54)

/* Inner shareable, write-back, 16-bit ASIDs, T1SZ = 16. */
#define TCR(t0sz) ((uint64_t)(t0sz) | 1 << 8 | 1 << 10 | 3 << 12 | 16 << 16 | 1 << 24 | 1 << 26 | 3 << 28 | 2ull << 30 | 1ull << 36)

extern char code_start[], code_end[], vec_record[], vec_eret[];
extern char t_access[], t_access_user[], t_empty[], t_load[], t_load_user[], t_forward[], t_forward_user[];
extern char t_loads[], t_loads_user[], t_pan[], t_svc[], t_ttbr[], t_tcr[], t_tlbi_va[], t_tlbi_asid[], t_chase[];

#define LOOP(name, body) ".globl _" name "\n_" name ":\n1:\n" body "  subs x0, x0, #1\n  b.ne 1b\n  hvc #0\n"

__asm__(
	".arch armv8.4-a\n"
	".p2align 11\n.globl _code_start\n_code_start:\n"
	/* x20 = ESR, x21 = FAR; goes on behind the instruction that faulted. */
	".globl _vec_record\n_vec_record:\n"
	"  .rept 16\n  mrs x20, esr_el1\n  mrs x21, far_el1\n  mrs x22, elr_el1\n  add x22, x22, #4\n  msr elr_el1, x22\n  eret\n  .p2align 7\n  .endr\n"
	".globl _vec_eret\n_vec_eret:\n"
	"  .rept 16\n  eret\n  .p2align 7\n  .endr\n"
	".globl _t_access\n_t_access:\n  mov x20, #0\n  ldr x2, [x1]\n  hvc #0\n"
	".globl _t_access_user\n_t_access_user:\n  mov x20, #0\n  ldtr x2, [x1]\n  hvc #0\n"
	LOOP("t_empty", "")
	LOOP("t_load", "  ldr x1, [x1]\n")
	LOOP("t_load_user", "  ldtr x1, [x1]\n")
	LOOP("t_forward", "  str x2, [x1]\n  ldr x2, [x1]\n")
	LOOP("t_forward_user", "  sttr x2, [x1]\n  ldtr x2, [x1]\n")
	LOOP("t_loads", "  ldr x2, [x1]\n  ldr x3, [x1, #8]\n  ldr x4, [x1, #16]\n  ldr x5, [x1, #24]\n  ldr x6, [x1, #32]\n  ldr x7, [x1, #40]\n")
	LOOP("t_loads_user", "  ldtr x2, [x1]\n  ldtr x3, [x1, #8]\n  ldtr x4, [x1, #16]\n  ldtr x5, [x1, #24]\n  ldtr x6, [x1, #32]\n  ldtr x7, [x1, #40]\n")
	LOOP("t_pan", "  msr pan, #0\n  msr pan, #1\n")
	LOOP("t_svc", "  svc #0\n")
	LOOP("t_ttbr", "  msr ttbr0_el1, x2\n  isb\n  ldr x5, [x1]\n  msr ttbr0_el1, x3\n  isb\n  ldr x5, [x1]\n")
	LOOP("t_tcr", "  msr tcr_el1, x6\n  msr ttbr0_el1, x2\n  isb\n  ldr x5, [x1]\n  msr tcr_el1, x7\n  msr ttbr0_el1, x3\n  isb\n  ldr x5, [x1]\n")
	LOOP("t_tlbi_va", "  tlbi vae1, x4\n  dsb nsh\n  isb\n")
	LOOP("t_tlbi_asid", "  tlbi aside1, x4\n  dsb nsh\n  isb\n")
	LOOP("t_chase", "  ldr x1, [x1]\n")
	".globl _code_end\n_code_end:\n");

static uint8_t *mem;
static uint64_t next_table = TABLES;

static uint64_t new_table(void) {
	uint64_t t = next_table;
	next_table += 4096;
	if (next_table > CHASE) {
		fprintf(stderr, "out of tables\n");
		exit(1);
	}
	return t;
}

static void map(uint64_t root, int level, uint64_t va, uint64_t ipa, uint64_t size, uint64_t attr) {
	for (uint64_t off = 0; off < size; off += 4096) {
		uint64_t table = root;
		for (int l = level; l < 3; l++) {
			uint64_t *e = (uint64_t *)(mem + table) + (((va + off) >> (39 - 9 * l)) & 511);
			if (!*e)
				*e = new_table() | 3;
			table = *e & 0xfffffffff000ull;
		}
		((uint64_t *)(mem + table))[((va + off) >> 12) & 511] = (ipa + off) | attr;
	}
}

static uint64_t root1, root4, root4b, root3, root2;
static hv_vcpu_t vcpu;
static hv_vcpu_exit_t *vexit;
static double ns_per_tick;

static uint64_t in_code(char *p) { return CODE + (uint64_t)(p - code_start); }

static void set(hv_reg_t r, uint64_t v) { CHECK(hv_vcpu_set_reg(vcpu, r, v)); }
static uint64_t get(hv_reg_t r) { uint64_t v; CHECK(hv_vcpu_get_reg(vcpu, r, &v)); return v; }
static void sys(hv_sys_reg_t r, uint64_t v) { CHECK(hv_vcpu_set_sys_reg(vcpu, r, v)); }
static uint64_t sys_get(hv_sys_reg_t r) { uint64_t v; CHECK(hv_vcpu_get_sys_reg(vcpu, r, &v)); return v; }

static void space(int t0sz, uint64_t root, uint64_t asid) {
	sys(HV_SYS_REG_TCR_EL1, TCR(t0sz));
	sys(HV_SYS_REG_TTBR0_EL1, root | asid << 48);
}

static double run(char *entry, uint64_t count) {
	set(HV_REG_X0, count);
	set(HV_REG_PC, in_code(entry));
	set(HV_REG_CPSR, 0x3c5 | 1 << 22);
	uint64_t t = mach_absolute_time();
	CHECK(hv_vcpu_run(vcpu));
	t = mach_absolute_time() - t;
	uint32_t ec = (uint32_t)(vexit->exception.syndrome >> 26);
	if (vexit->reason != HV_EXIT_REASON_EXCEPTION || ec != 0x16) {
		fprintf(stderr, "unexpected exit reason=%d syndrome=0x%llx va=0x%llx pc=0x%llx\n", vexit->reason,
			vexit->exception.syndrome, vexit->exception.virtual_address, get(HV_REG_PC));
		exit(1);
	}
	return t * ns_per_tick / count;
}

static double best(char *entry, uint64_t count, uint64_t x1) {
	double b = 1e9;
	for (int i = 0; i < 5; i++) {
		set(HV_REG_X1, x1);
		double t = run(entry, count);
		if (t < b)
			b = t;
	}
	return b;
}

static void access_at(const char *what, char *entry, uint64_t va) {
	sys(HV_SYS_REG_VBAR_EL1, in_code(vec_record));
	set(HV_REG_X1, va);
	run(entry, 1);
	uint64_t esr = get(HV_REG_X20);
	if (!esr)
		printf("  %-52s %016llx  reads %llx\n", what, va, get(HV_REG_X2));
	else
		printf("  %-52s %016llx  fault, status 0x%02llx, FAR %s\n", what, va, esr & 0x3f, get(HV_REG_X21) == va ? "exact" : "changed");
}

int main(void) {
	mach_timebase_info_data_t tb;
	mach_timebase_info(&tb);
	ns_per_tick = (double)tb.numer / tb.denom;

	CHECK(hv_vm_create(NULL));
	mem = mmap(NULL, MEM_SIZE, PROT_READ | PROT_WRITE, MAP_ANON | MAP_PRIVATE, -1, 0);
	memcpy(mem + CODE_IPA, code_start, code_end - code_start);

	root1 = new_table(), root4 = new_table(), root4b = new_table(), root3 = new_table(), root2 = new_table();
	/* EL0 may read the code, so PAN hides it from EL1 loads while EL1 still runs it. */
	map(root1, 0, CODE, CODE_IPA, 0x10000, PAGE | RO | EL0 | UXN);
	map(root1, 0, STATE, DATA_IPA, 0x10000, PAGE | EL0 | PXN | UXN);
	map(root1, 0, HIGH, DATA_IPA + 0x10000, 0x10000, PAGE | NG | PXN | UXN);
	uint64_t guest = PAGE | NG | PXN | UXN;
	map(root4, 0, LOW, CHASE, CHASE_SIZE, guest);
	map(root4, 0, LOW32, CHASE, CHASE_SIZE, guest);
	map(root4b, 0, LOW32, CHASE, CHASE_SIZE, guest);
	map(root3, 1, LOW32, CHASE, CHASE_SIZE, guest);
	map(root2, 1, LOW32, CHASE, CHASE_SIZE, guest);

	/* One line in each page, in random order; the values are offsets until a base is added. */
	uint32_t pages = CHASE_SIZE / 4096, *order = malloc(pages * 4);
	for (uint32_t i = 0; i < pages; i++)
		order[i] = i;
	srandom(1);
	for (uint32_t i = pages - 1; i > 0; i--) {
		uint32_t j = random() % (i + 1), t = order[i];
		order[i] = order[j], order[j] = t;
	}
	#define SPOT(p) ((uint64_t)(p) * 4096 + ((p) * 37 % 64) * 64)

	CHECK(hv_vm_map(mem, 0, MEM_SIZE, HV_MEMORY_READ | HV_MEMORY_WRITE | HV_MEMORY_EXEC));
	CHECK(hv_vcpu_create(&vcpu, &vexit, NULL));
	uint64_t mmfr0 = sys_get(HV_SYS_REG_ID_AA64MMFR0_EL1), mmfr1 = sys_get(HV_SYS_REG_ID_AA64MMFR1_EL1);
	printf("ASID bits field %llu (2 = 16 bits), PAN field %llu (3 = with EPAN)\n", mmfr0 >> 4 & 15, mmfr1 >> 20 & 15);
	sys(HV_SYS_REG_MAIR_EL1, 0xff);
	sys(HV_SYS_REG_TTBR1_EL1, root1);
	sys(HV_SYS_REG_SCTLR_EL1, 0x30d00800 | 1 | 4 | 1 << 12);
	space(16, root4, 1);

	*(uint64_t *)(mem + DATA_IPA) = STATE;
	*(uint64_t *)(mem + DATA_IPA + 0x10000) = HIGH;
	*(uint64_t *)(mem + CHASE) = LOW;
	printf("Accesses at EL1 with PAN set, T0SZ = T1SZ = 16:\n");
	access_at("low canonical, LDR", t_access, LOW);
	access_at("high canonical, LDR", t_access, HIGH);
	access_at("runtime data, LDR (a guest access)", t_access, STATE);
	access_at("runtime data, LDTR (our access)", t_access_user, STATE);
	access_at("runtime code, LDR (a guest access)", t_access, CODE);
	access_at("guest page, LDTR", t_access_user, LOW);
	access_at("above the low half", t_access, 0x0000800000000000ull);
	access_at("not canonical", t_access, 0x123456789abcdef0ull);
	access_at("not canonical, only the top byte wrong", t_access, 0x0100000000000000ull | LOW);
	access_at("not canonical, only the top byte wrong", t_access, HIGH & ~(1ull << 60));

	sys(HV_SYS_REG_VBAR_EL1, in_code(vec_eret));
	const uint64_t n = 20000000;
	*(uint64_t *)(mem + DATA_IPA + 0x10000) = HIGH;
	double empty = best(t_empty, n, 0);
	printf("Costs in ns, the empty loop (%.2f) not taken off:\n", empty);
	printf("  dependent LDR / LDTR             %.2f / %.2f\n", best(t_load, n, HIGH), best(t_load_user, n, STATE));
	printf("  store and load, LDR / LDTR       %.2f / %.2f\n", best(t_forward, n, HIGH + 64), best(t_forward_user, n, STATE + 64));
	printf("  six loads, LDR / LDTR            %.2f / %.2f\n", best(t_loads, n, HIGH), best(t_loads_user, n, STATE));
	printf("  MSR PAN, twice                   %.2f\n", best(t_pan, n, 0));
	printf("  SVC and ERET at EL1              %.2f\n", best(t_svc, n / 4, 0));

	set(HV_REG_X2, root4 | 1ull << 48);
	set(HV_REG_X3, root4b | 2ull << 48);
	printf("  TTBR0, ISB and a load            %.2f\n", best(t_ttbr, n / 10, LOW32) / 2);
	set(HV_REG_X3, root2 | 3ull << 48);
	set(HV_REG_X6, TCR(16));
	set(HV_REG_X7, TCR(32));
	printf("  TCR, TTBR0, ISB and a load       %.2f\n", best(t_tcr, n / 10, LOW32) / 2);
	set(HV_REG_X4, LOW32 >> 12 | 1ull << 48);
	printf("  TLBI VAE1, DSB, ISB              %.2f\n", best(t_tlbi_va, n / 20, 0));
	set(HV_REG_X4, 5ull << 48);
	printf("  TLBI ASIDE1, DSB, ISB            %.2f\n", best(t_tlbi_asid, n / 20, 0));

	printf("Random loads over %llu MB of 4 KiB pages, ns:\n", CHASE_SIZE / MB);
	struct { const char *name; int t0sz; uint64_t root, base; } walks[] = {
		{"T0SZ = 32, 3 levels", 32, root2, LOW32}, {"T0SZ = 25, 3 levels", 25, root3, LOW32},
		{"T0SZ = 16, 4 levels, low", 16, root4b, LOW32}, {"T0SZ = 16, 4 levels, high", 16, root4, LOW},
	};
	for (int round = 0; round < 2; round++)
		for (int w = 0; w < 4; w++) {
			for (uint32_t i = 0; i < pages; i++)
				*(uint64_t *)(mem + CHASE + SPOT(order[i])) = walks[w].base + SPOT(order[(i + 1) % pages]);
			space(walks[w].t0sz, walks[w].root, 10 + w);
			printf("  %-28s %.1f\n", walks[w].name, best(t_chase, 2000000, walks[w].base + SPOT(order[0])));
		}
	return 0;
}
