#NO_APP
	.file	"fpu.c"
	.text
	.align	2
	.globl	sum
	.type	sum, @function
sum:
	move.l 4(%sp),%a0
	tst.l 8(%sp)
	jeq .L4
	move.l 8(%sp),%d0
	subq.l #1,%d0
	fmovecr #0xf,%fp0
.L3:
	fmove.d (%a0)+,%fp1
	fmul.d #0x3ff8000000000000,%fp1
	fadd.x %fp1,%fp0
	dbra %d0,.L3
	clr.w %d0
	subq.l #1,%d0
	jcc .L3
	rts
.L4:
	fmovecr #0xf,%fp0
	rts
	.size	sum, .-sum
	.align	2
	.globl	cmp
	.type	cmp, @function
cmp:
	fmove.d 4(%sp),%fp0
	fcmp.d 12(%sp),%fp0
	fjlt .L14
	fjne .L12
	moveq #2,%d0
	rts
.L14:
	moveq #1,%d0
	rts
.L12:
	moveq #3,%d0
	rts
	.size	cmp, .-cmp
	.align	2
	.globl	toint
	.type	toint, @function
toint:
	fintrz.d 4(%sp),%fp0
	fmove.l %fp0,%d0
	rts
	.size	toint, .-toint
	.align	2
	.globl	fromint
	.type	fromint, @function
fromint:
	fmove.l 4(%sp),%fp0
	rts
	.size	fromint, .-fromint
	.align	2
	.globl	tob
	.type	tob, @function
tob:
	fintrz.s 4(%sp),%fp0
	fmove.w %fp0,%d0
	rts
	.size	tob, .-tob
	.align	2
	.globl	idx
	.type	idx, @function
idx:
	move.l 4(%sp),%d0
	lsl.l #3,%d0
	fmove.s f,%fp0
	lea tab,%a0
	fmove.d (%a0,%d0.l),%fp1
	fdiv.x %fp0,%fp1
	fmove.x %fp1,%fp0
	rts
	.size	idx, .-idx
	.align	2
	.globl	ext
	.type	ext, @function
ext:
	fmove.x 4(%sp),%fp0
	fmul.x ld,%fp0
	rts
	.size	ext, .-ext
	.align	2
	.globl	root
	.type	root, @function
root:
	fmove.d 4(%sp),%fp1
	fsqrt.x %fp1,%fp0
	fabs.x %fp1,%fp1
	fadd.x %fp1,%fp0
	rts
	.size	root, .-root
	.align	2
	.globl	many
	.type	many, @function
many:
	fmovem #28,-(%sp)
	fmove.d tab,%fp3
	fmul.d #0x3ff8000000000000,%fp3
	fmove.d tab+8,%fp4
	fmul.d #0x3ff8000000000000,%fp4
	fadd.x %fp3,%fp4
	fmovecr #0xf,%fp1
	lea tab,%a0
.L30:
	fmove.d (%a0)+,%fp0
	fmul.d #0x3ff8000000000000,%fp0
	fadd.x %fp0,%fp1
	cmp.l #tab+24,%a0
	jne .L30
	fmovecr #0xf,%fp0
	lea tab,%a0
.L31:
	fmove.d (%a0)+,%fp2
	fmul.d #0x3ff8000000000000,%fp2
	fadd.x %fp2,%fp0
	cmp.l #tab+32,%a0
	jne .L31
	fmul.d 56(%sp),%fp1
	fmul.d 64(%sp),%fp0
	fadd.x %fp0,%fp1
	fmul.d 48(%sp),%fp4
	fadd.x %fp4,%fp1
	fmove.d 40(%sp),%fp0
	fmul.x %fp3,%fp0
	fadd.x %fp1,%fp0
	fmovem (%sp)+,#56
	rts
	.size	many, .-many
	.align	2
	.globl	isgt
	.type	isgt, @function
isgt:
	fmove.s 4(%sp),%fp0
	fcmp.s #0x40000000,%fp0
	fsgt %d0
	ext.w %d0
	ext.l %d0
	neg.l %d0
	rts
	.size	isgt, .-isgt
	.globl	ld
	.section	.bss
	.align	2
	.type	ld, @object
	.size	ld, 12
ld:
	.zero	12
	.globl	f
	.align	2
	.type	f, @object
	.size	f, 4
f:
	.zero	4
	.globl	tab
	.align	2
	.type	tab, @object
	.size	tab, 32
tab:
	.zero	32
	.ident	"GCC: (Ubuntu 15.2.0-16ubuntu1) 15.2.0"
	.section	.note.GNU-stack,"",@progbits
