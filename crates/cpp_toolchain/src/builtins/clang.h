void __builtin_assume(int condition);
void __builtin_assume_separate_storage(const void *left, const void *right);
void __builtin_debugtrap(void);

void *__builtin_thread_pointer(void);
void *__builtin_dwarf_cfa(void);

float __builtin_canonicalizef(float value);
double __builtin_canonicalize(double value);
long double __builtin_canonicalizel(long double value);
