	.text
start:	fjeq far
	fjne start
	fbeq.l start
	jra far
	jbsr far
	jeq far
	fmove.x %fp0,-(%sp)
	.space 40000
far:	rts
