; Runs the test cases of the `amd64` test program one after the other, each from a
; clean CPU state, and stores what the CPU looks like at the exception that
; ends it. A multiboot kernel, so QEMU loads it with -kernel. Nothing in it
; depends on the emulator, so both sides run the same bytes.
;
; The addresses and the layout of a case and a result are also in
; layout.rs.

bits 32
org 0x100000

CASES       equ 0x01000000
RESULTS     equ 0x04000000
CASE_SIZE   equ 1024
RESULT_SIZE equ 1536
MAPPED      equ 0x08a00000

CODE        equ 0x400000
DATA        equ 0x410000
READONLY    equ 0x412000
STACK       equ 0x416000
WINDOW      equ 0x800               ; of the case's memory in DATA and STACK

; Page tables, 4 KiB each.
PML4        equ 0x200000
PDPT        equ 0x201000
PD          equ 0x202000
PT          equ 0x203000
HARNESS_STACK equ 0x20c000
IST1        equ 0x20e000
IST2        equ 0x210000
TSS         equ 0x211000
GDT         equ 0x212000
IDT         equ 0x213000

CR0_VALUE   equ 0x80010033          ; PG, WP, NE, ET, MP, PE
CR4_VALUE   equ 0x620               ; OSXMMEXCPT, OSFXSR, PAE
EFER_VALUE  equ 0x901               ; NXE, LME, SCE

; Case
C_GPR       equ 0
C_FRAME     equ 128                 ; RIP, CS, RFLAGS, RSP, SS
C_SEGS      equ 168                 ; DS, ES, FS, GS
C_FSBASE    equ 176
C_GSBASE    equ 184
C_KGSBASE   equ 192
C_FX        equ 256
C_CODE      equ 768
C_DATA      equ 832
C_STACK     equ 896

; Result
R_GPR       equ 0
R_VECTOR    equ 128
R_ERROR     equ 136
R_FRAME     equ 144                 ; RIP, CS, RFLAGS, RSP, SS
R_CR2       equ 184
R_SEGS      equ 192
R_FSBASE    equ 200
R_GSBASE    equ 208
R_KGSBASE   equ 216
R_CR8       equ 224
R_CR0       equ 232
R_HANDLER_SP equ 240
R_STAR      equ 248
R_FX        equ 256
R_DATA      equ 768
R_STACK     equ 896
R_LSTAR     equ 1024
R_CSTAR     equ 1032
R_SFMASK    equ 1040
R_CR4       equ 1048
R_EFER      equ 1056

MSR_EFER    equ 0xc0000080
MSR_STAR    equ 0xc0000081
MSR_LSTAR   equ 0xc0000082
MSR_CSTAR   equ 0xc0000083
MSR_SFMASK  equ 0xc0000084
MSR_FSBASE  equ 0xc0000100
MSR_GSBASE  equ 0xc0000101
MSR_KGSBASE equ 0xc0000102

header:
    dd 0x1badb002, 0x00010000, -(0x1badb002 + 0x00010000)
    dd header, 0x100000, 0, 0, start

align 8
gdt32:
    dq 0, 0x00cf9b000000ffff, 0x00cf93000000ffff
gdt32_ptr:
    dw 23
    dd gdt32

start:
    cli
    cld
    mov al, 0xff
    out 0x21, al
    out 0xa1, al
    lgdt [gdt32_ptr]
    jmp 8:.flat
.flat:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov esp, HARNESS_STACK

    ; INT3 over what the firmware left in low memory, for branches cut to 16 bits.
    mov eax, 0xcccccccc
    xor edi, edi
    mov ecx, 0x9f000 / 4
    rep stosd

    mov edi, PML4
    xor eax, eax
    mov ecx, 0x14000 / 4
    rep stosd

    ; The memory in use, and the same again at 0xffff800000000000.
    mov dword [PML4], PDPT | 7
    mov dword [PML4 + 256 * 8], PDPT | 7
    mov dword [PDPT], PD | 7
    mov edi, PD
    mov eax, 0x83
    mov ecx, MAPPED / 0x200000
.pd:
    mov [edi], eax
    add eax, 0x200000
    add edi, 8
    loop .pd
    mov dword [PD + 2 * 8], PT | 7
    mov esi, pages
.pt:
    lodsd
    test eax, eax
    jz .paged
    mov edi, eax
    shr edi, 12
    and edi, 511
    mov [PT + edi * 8], eax
    lodsd
    mov [PT + edi * 8 + 4], eax
    jmp .pt
.paged:

    mov eax, CR4_VALUE
    mov cr4, eax
    mov eax, PML4
    mov cr3, eax
    mov ecx, MSR_EFER
    xor edx, edx
    mov eax, EFER_VALUE
    wrmsr
    mov eax, CR0_VALUE
    mov cr0, eax
    mov esi, gdt
    mov edi, GDT
    mov ecx, (gdt.end - gdt) / 4
    rep movsd
    lgdt [gdt_ptr]
    jmp 8:long_start

%macro page 3                       ; address, low bits, high bits
    dd (%1) | (%2), %3
%endmacro
NX equ 0x80000000
pages:
    page CODE, 7, 0
    page CODE + 0x1000, 7, 0
    page DATA, 7, NX
    page DATA + 0x1000, 7, NX
    page READONLY, 5, NX
    page DATA + 0x5000, 3, NX       ; for the supervisor
    page STACK, 7, NX
    page STACK + 0x1000, 7, NX
    dd 0

gdt_ptr:
    dw gdt.end - gdt - 1
    dq GDT

%macro descriptor 4                 ; base, limit, access byte, flags
    dw (%2) & 0xffff, (%1) & 0xffff
    db ((%1) >> 16) & 0xff, %3, ((%2) >> 16) & 15 | (%4) << 4, ((%1) >> 24) & 0xff
%endmacro
%macro gate 3                       ; selector, offset, access byte
    dw (%2) & 0xffff, %1
    db 0, %3
    dw ((%2) >> 16) & 0xffff
    dq 0
%endmacro

align 8
gdt:
    dq 0
    descriptor 0, 0xfffff, 0x9b, 10         ; 08 kernel code
    descriptor 0, 0xfffff, 0x93, 12         ; 10 kernel data
    descriptor 0, 0xfffff, 0xfb, 12         ; 18 user code, 32 bits
    descriptor 0, 0xfffff, 0xf3, 12         ; 20 user data
    descriptor 0, 0xfffff, 0xfb, 10         ; 28 user code
    descriptor TSS, 0x67, 0x89, 0           ; 30 TSS
    dq 0
    descriptor 0, 0xfffff, 0x9b, 12         ; 40 kernel code, 32 bits
    descriptor 0x400000, 0xffff, 0xfb, 0    ; 48 user code, 16 bits
    descriptor 0, 0xfffff, 0x9e, 10         ; 50 conforming code
    descriptor DATA, 0xfff, 0xf2, 4         ; 58 small user data
    descriptor 0, 0xfffff, 0x72, 12         ; 60 not present
    gate 0x08, CODE + 0xa00, 0xec           ; 68 call gate for the user
    descriptor 0x100000 + ldt - $$, ldt.end - ldt - 1, 0x82, 0 ; 78 LDT
    dq 0
    descriptor 0, 0xfffff, 0xf8, 10         ; 88 execute-only code
    descriptor DATA, 0x7ff, 0xf6, 4         ; 90 expand-down data
    descriptor 0, 0xfffff, 0xfa, 14         ; 98 L and D
    gate 0x50, CODE + 0xb00, 0xec           ; a0 call gate to conforming code
    descriptor 0, 0xfffff, 0xf0, 12         ; b0 read-only data
    gate 0x08, CODE + 0xc00, 0x8c           ; b8 call gate for the kernel
    gate 0x40, CODE + 0xd00, 0xec           ; c8 call gate to 32-bit code
    descriptor 0, 0xfffff, 0xba, 10         ; d8 code with DPL 1
    descriptor 0, 0xfffff, 0x92, 12         ; e0 kernel data, not accessed
    descriptor 0, 0xfffff, 0x7a, 10         ; e8 user code, not present
.end:

align 8
ldt:
    descriptor 0, 0xfffff, 0xf2, 12
    descriptor 0, 0xfffff, 0xfa, 10
.end:

bits 64
default rel

%macro write_msr 2                  ; number, address of the value
    mov ecx, %1
    mov eax, [%2]
    mov edx, [%2 + 4]
    wrmsr
%endmacro
%macro read_msr 2                   ; number, address for the value
    mov ecx, %1
    rdmsr
    mov [%2], eax
    mov [%2 + 4], edx
%endmacro

long_start:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov rsp, HARNESS_STACK

    mov qword [abs TSS + 4], HARNESS_STACK
    mov qword [abs TSS + 0x24], IST1
    mov qword [abs TSS + 0x2c], IST2
    mov word [abs TSS + 0x66], 0x68

    ; Gates to the stubs, on stack IST1 and open to the user.
    mov rdi, IDT
    lea rbx, [stubs]
    mov ecx, 256
.gate:
    mov [rdi], bx
    mov word [rdi + 2], 8
    mov word [rdi + 4], 0xee01
    mov rax, rbx
    shr rax, 16
    mov [rdi + 6], eax
    add rdi, 16
    add rbx, 16
    loop .gate
    mov byte [abs IDT + 0x41 * 16 + 4], 0       ; on the stack for CPL 0
    mov byte [abs IDT + 0x42 * 16 + 4], 2
    mov byte [abs IDT + 0x43 * 16 + 5], 0x6e    ; not present
    mov byte [abs IDT + 0x44 * 16 + 5], 0xef    ; trap gate
    mov word [abs IDT + 0x45 * 16 + 2], 0x50    ; conforming code
    mov byte [abs IDT + 0x46 * 16 + 5], 0xe6    ; 16-bit gate
    mov byte [abs IDT + 0x47 * 16 + 11], 0x80   ; an offset that is not canonical
    mov byte [abs IDT + 0x48 * 16 + 5], 0x8e    ; for the kernel
    mov word [abs IDT + 0x49 * 16 + 2], 0x28    ; user code
    mov word [abs IDT + 0x4a * 16 + 2], 0x40    ; 32-bit code
    mov word [abs IDT + 0x4b * 16 + 2], 0       ; null selector
    lidt [idt_ptr]

next_case:
    mov rbp, [current]
    cmp dword [count], 0
    je done
    dec dword [count]

    ; Everything a case can have changed goes back.
    mov rax, CR0_VALUE
    mov cr0, rax
    mov rax, CR4_VALUE
    mov cr4, rax
    xor eax, eax
    mov cr2, rax
    mov cr8, rax
    lea rsi, [gdt]
    mov edi, GDT
    mov ecx, (gdt.end - gdt) / 8
    rep movsq
    lgdt [gdt_ptr]
    mov ax, 0x30
    ltr ax
    mov ax, 0x78
    lldt ax
    write_msr MSR_EFER, efer
    write_msr MSR_STAR, star
    write_msr MSR_LSTAR, lstar
    write_msr MSR_CSTAR, cstar
    write_msr MSR_SFMASK, sfmask

    mov rax, 0xcccccccccccccccc
    xor edi, edi
    mov ecx, 512
    rep stosq
    mov edi, DATA
    xor eax, eax
    mov ecx, 512
    rep stosq
    mov edi, STACK
    mov ecx, 1024
    rep stosq
    mov rax, 0xcccccccccccccccc
    mov edi, CODE
    mov ecx, 1024
    rep stosq
    lea rsi, [rbp + C_CODE]
    mov edi, CODE + 0x100
    mov ecx, 8
    rep movsq
    lea rsi, [rbp + C_DATA]
    mov edi, DATA + WINDOW
    mov ecx, 8
    rep movsq
    lea rsi, [rbp + C_STACK]
    mov edi, STACK + WINDOW
    mov ecx, 8
    rep movsq

    mov es, [rbp + C_SEGS + 2]
    mov fs, [rbp + C_SEGS + 4]
    mov gs, [rbp + C_SEGS + 6]
    write_msr MSR_FSBASE, rbp + C_FSBASE
    write_msr MSR_GSBASE, rbp + C_GSBASE
    write_msr MSR_KGSBASE, rbp + C_KGSBASE
    o64 fxrstor [rbp + C_FX]

    lea rsp, [rbp + C_FRAME]
    mov ds, [rbp + C_SEGS]
    mov rax, [rbp + C_GPR + 0 * 8]
    mov rcx, [rbp + C_GPR + 1 * 8]
    mov rdx, [rbp + C_GPR + 2 * 8]
    mov rbx, [rbp + C_GPR + 3 * 8]
    mov rsi, [rbp + C_GPR + 6 * 8]
    mov rdi, [rbp + C_GPR + 7 * 8]
    mov r8, [rbp + C_GPR + 8 * 8]
    mov r9, [rbp + C_GPR + 9 * 8]
    mov r10, [rbp + C_GPR + 10 * 8]
    mov r11, [rbp + C_GPR + 11 * 8]
    mov r12, [rbp + C_GPR + 12 * 8]
    mov r13, [rbp + C_GPR + 13 * 8]
    mov r14, [rbp + C_GPR + 14 * 8]
    mov r15, [rbp + C_GPR + 15 * 8]
    mov rbp, [rbp + C_GPR + 5 * 8]
    iretq

done:
    mov dx, 0xf4
    xor eax, eax
    out dx, al
.stop:
    cli
    hlt
    jmp .stop

handler:
    cld
    push rax
    mov rax, [result]
    mov [rax + R_GPR + 1 * 8], rcx
    mov [rax + R_GPR + 2 * 8], rdx
    mov [rax + R_GPR + 3 * 8], rbx
    mov [rax + R_GPR + 5 * 8], rbp
    mov [rax + R_GPR + 6 * 8], rsi
    mov [rax + R_GPR + 7 * 8], rdi
    mov [rax + R_GPR + 8 * 8], r8
    mov [rax + R_GPR + 9 * 8], r9
    mov [rax + R_GPR + 10 * 8], r10
    mov [rax + R_GPR + 11 * 8], r11
    mov [rax + R_GPR + 12 * 8], r12
    mov [rax + R_GPR + 13 * 8], r13
    mov [rax + R_GPR + 14 * 8], r14
    mov [rax + R_GPR + 15 * 8], r15
    mov rbx, rax
    pop rax
    mov [rbx + R_GPR], rax
    mov [rbx + R_HANDLER_SP], rsp
    mov [rbx + R_SEGS], ds
    mov ax, 0x10
    mov ds, ax
    mov rax, cr0
    mov [rbx + R_CR0], rax
    mov rax, cr4
    mov [rbx + R_CR4], rax
    mov eax, CR0_VALUE
    mov cr0, rax
    mov rax, CR4_VALUE
    mov cr4, rax
    o64 fxsave [rbx + R_FX]

    mov rsi, rsp
    mov [rbx + R_SEGS + 2], es
    mov ax, 0x10
    mov es, ax
    lea rdi, [rbx + R_VECTOR]
    mov ecx, 7                      ; vector, error code and frame
    rep movsq
    mov rax, [rbx + R_FRAME + 24]
    mov [rbx + R_GPR + 4 * 8], rax
    mov ss, [data_selector]
    mov rsp, HARNESS_STACK

    mov rax, cr2
    mov [rbx + R_CR2], rax
    mov rax, cr8
    mov [rbx + R_CR8], rax
    mov [rbx + R_SEGS + 4], fs
    mov [rbx + R_SEGS + 6], gs
    read_msr MSR_FSBASE, rbx + R_FSBASE
    read_msr MSR_GSBASE, rbx + R_GSBASE
    read_msr MSR_KGSBASE, rbx + R_KGSBASE
    read_msr MSR_STAR, rbx + R_STAR
    read_msr MSR_LSTAR, rbx + R_LSTAR
    read_msr MSR_CSTAR, rbx + R_CSTAR
    read_msr MSR_SFMASK, rbx + R_SFMASK
    read_msr MSR_EFER, rbx + R_EFER

    mov esi, DATA + WINDOW - 32
    lea rdi, [rbx + R_DATA]
    mov ecx, 16
    rep movsq
    mov esi, STACK + WINDOW - 64
    lea rdi, [rbx + R_STACK]
    mov ecx, 16
    rep movsq

    add qword [current], CASE_SIZE
    add qword [result], RESULT_SIZE
    jmp next_case

align 16
stubs:
%assign n 0
%rep 256
    align 16
%if !(n == 8 || (n >= 10 && n <= 14) || n == 17)
    push 0
%endif
    push n
    jmp near handler
%assign n n + 1
%endrep

align 8
idt_ptr:
    dw 0xfff
    dq IDT
align 8
current: dq CASES
result:  dq RESULTS
efer:    dq EFER_VALUE
star:    dq 0x001b000800000000
lstar:   dq CODE + 0x800
cstar:   dq CODE + 0x900
sfmask:  dq 0x4700
data_selector: dw 0x10

    times 0x8000 - 4 - ($ - $$) db 0
count:   dd 0
