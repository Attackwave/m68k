/* gcc -m68000 -m68881 -O2 -ffast-math -fno-pic -fomit-frame-pointer -S fpu.c */
double tab[4]; float f; long double ld;
double sum(const double *p, int n){double s=0;while(n--)s+=*p++*1.5;return s;}
int cmp(double a,double b){return a<b?1:a==b?2:3;}
int toint(double a){return (int)a;}
double fromint(int i){return i;}
unsigned char tob(float a){return (unsigned char)a;}
double idx(int i){return tab[i]/f;}
long double ext(long double a){return a*ld;}
double root(double x){return __builtin_sqrt(x)+__builtin_fabs(-x);}
double many(double a,double b,double c,double d){double w=sum(tab,1),x=sum(tab,2),y=sum(tab,3),z=sum(tab,4);return w*a+x*b+y*c+z*d;}
int isgt(float a){return a>2.0f;}
