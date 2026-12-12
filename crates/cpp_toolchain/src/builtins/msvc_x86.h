void __faststorefence(void);
void _mm_pause(void);
void _mm_mfence(void);
void _mm_lfence(void);
void _mm_sfence(void);

unsigned __int64 __rdtsc(void);
unsigned __int64 __rdtscp(unsigned int *auxiliary);

void __cpuid(int cpu_info[4], int function);
void __cpuidex(int cpu_info[4], int function, int subfunction);
