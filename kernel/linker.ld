/*
 * vibeOS kernel layout. Linked at the top 2 GiB of the TTBR1 half; the boot code maps this
 * range onto wherever QEMU loaded the image (any 2 MiB aligned physical address).
 * Section boundaries are page aligned so the final page tables can apply W^X per section.
 */
ENTRY(_start)

KERNEL_VBASE = 0xFFFFFFFF80000000;

SECTIONS
{
    . = KERNEL_VBASE;
    __kernel_start = .;

    .text : {
        KEEP(*(.text.head))
        *(.text.boot)
        *(.text .text.*)
    }
    . = ALIGN(4096);
    __text_end = .;

    .rodata : {
        *(.rodata .rodata.*)
        . = ALIGN(8);
        __ktests_start = .;
        KEEP(*(.ktests))
        __ktests_end = .;
    }
    . = ALIGN(4096);
    __rodata_end = .;

    .data : {
        *(.data .data.*)
        *(.got .got.*)
    }
    . = ALIGN(16);
    __bss_start = .;
    .bss (NOLOAD) : {
        *(.bss .bss.*)
        *(COMMON)
    }
    . = ALIGN(4096);
    __bss_end = .;

    /* Early page tables: written with the MMU off, outside .bss so clearing .bss (done with
     * the MMU on) never touches them. Kept forever: secondary CPUs use them as identity map. */
    .boot_pt (NOLOAD) : ALIGN(4096) {
        __boot_pt_start = .;
        *(.boot_pt)
        __boot_pt_end = .;
    }
    . = ALIGN(4096);
    __kernel_end = .;
    __kernel_size = __kernel_end - __kernel_start;

    /DISCARD/ : {
        *(.comment*)
        *(.note*)
        *(.eh_frame*)
        *(.ARM.exidx*)
    }
}
