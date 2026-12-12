long __builtin_expect(long expression, long expected);
long __builtin_expect_with_probability(long expression, long expected, double probability);

void __builtin_unreachable(void);
void __builtin_trap(void);
void __builtin_prefetch(const void *address, ...);
void *__builtin_alloca(unsigned long bytes);
void *__builtin_alloca_with_align(unsigned long bytes, unsigned long alignment);
void *__builtin_assume_aligned(const void *pointer, unsigned long alignment, ...);

int __builtin_constant_p(...);
int __builtin_clz(unsigned int value);
int __builtin_clzl(unsigned long value);
int __builtin_clzll(unsigned long long value);
int __builtin_ctz(unsigned int value);
int __builtin_ctzl(unsigned long value);
int __builtin_ctzll(unsigned long long value);
int __builtin_clrsb(int value);
int __builtin_clrsbl(long value);
int __builtin_clrsbll(long long value);
int __builtin_ffs(int value);
int __builtin_ffsl(long value);
int __builtin_ffsll(long long value);
int __builtin_popcount(unsigned int value);
int __builtin_popcountl(unsigned long value);
int __builtin_popcountll(unsigned long long value);
int __builtin_parity(unsigned int value);
int __builtin_parityl(unsigned long value);
int __builtin_parityll(unsigned long long value);

unsigned short __builtin_bswap16(unsigned short value);
unsigned int __builtin_bswap32(unsigned int value);
unsigned long long __builtin_bswap64(unsigned long long value);

int __builtin_abs(int value);
long __builtin_labs(long value);
long long __builtin_llabs(long long value);

float __builtin_fabsf(float value);
double __builtin_fabs(double value);
long double __builtin_fabsl(long double value);
float __builtin_sqrtf(float value);
double __builtin_sqrt(double value);
long double __builtin_sqrtl(long double value);
float __builtin_copysignf(float value, float sign);
double __builtin_copysign(double value, double sign);
long double __builtin_copysignl(long double value, long double sign);

float __builtin_inff(void);
double __builtin_inf(void);
long double __builtin_infl(void);
float __builtin_nanf(const char *tag);
double __builtin_nan(const char *tag);
long double __builtin_nanl(const char *tag);
float __builtin_huge_valf(void);
double __builtin_huge_val(void);
long double __builtin_huge_vall(void);

int __builtin_isfinite(double value);
int __builtin_isinf(double value);
int __builtin_isnan(double value);
int __builtin_isnormal(double value);
int __builtin_signbit(double value);

void *__builtin_memcpy(void *destination, const void *source, unsigned long count);
void *__builtin_memmove(void *destination, const void *source, unsigned long count);
void *__builtin_memset(void *destination, int value, unsigned long count);
int __builtin_memcmp(const void *left, const void *right, unsigned long count);
unsigned long __builtin_strlen(const char *text);
char *__builtin_strcpy(char *destination, const char *source);
char *__builtin_strcat(char *destination, const char *source);
int __builtin_strcmp(const char *left, const char *right);

void *__builtin_frame_address(unsigned int level);
void *__builtin_return_address(unsigned int level);
