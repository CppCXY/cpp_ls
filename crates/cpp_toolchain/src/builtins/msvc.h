unsigned int _rotl(unsigned int value, int count);
unsigned int _rotr(unsigned int value, int count);
unsigned long _lrotl(unsigned long value, int count);
unsigned long _lrotr(unsigned long value, int count);
unsigned short _rotl16(unsigned short value, int count);
unsigned short _rotr16(unsigned short value, int count);
unsigned __int64 _rotl64(unsigned __int64 value, int count);
unsigned __int64 _rotr64(unsigned __int64 value, int count);

unsigned short _byteswap_ushort(unsigned short value);
unsigned long _byteswap_ulong(unsigned long value);
unsigned __int64 _byteswap_uint64(unsigned __int64 value);

unsigned char _BitScanForward(unsigned long *index, unsigned long mask);
unsigned char _BitScanReverse(unsigned long *index, unsigned long mask);
unsigned char _BitScanForward64(unsigned long *index, unsigned __int64 mask);
unsigned char _BitScanReverse64(unsigned long *index, unsigned __int64 mask);

long _InterlockedIncrement(long volatile *value);
long _InterlockedDecrement(long volatile *value);
long _InterlockedExchange(long volatile *target, long value);
long _InterlockedCompareExchange(long volatile *target, long value, long compared);
long _InterlockedAdd(long volatile *target, long value);
long _InterlockedAnd(long volatile *target, long mask);
long _InterlockedOr(long volatile *target, long mask);
long _InterlockedXor(long volatile *target, long mask);

__int64 _InterlockedIncrement64(__int64 volatile *value);
__int64 _InterlockedDecrement64(__int64 volatile *value);
__int64 _InterlockedExchange64(__int64 volatile *target, __int64 value);
__int64 _InterlockedCompareExchange64(__int64 volatile *target, __int64 value, __int64 compared);
__int64 _InterlockedAdd64(__int64 volatile *target, __int64 value);
__int64 _InterlockedAnd64(__int64 volatile *target, __int64 mask);
__int64 _InterlockedOr64(__int64 volatile *target, __int64 mask);
__int64 _InterlockedXor64(__int64 volatile *target, __int64 mask);

void *_InterlockedCompareExchangePointer(void *volatile *target, void *value, void *compared);
void *_InterlockedExchangePointer(void *volatile *target, void *value);

void _ReadBarrier(void);
void _WriteBarrier(void);
void _ReadWriteBarrier(void);
void __fastfail(unsigned int code);
void __debugbreak(void);

void *_ReturnAddress(void);
void *_AddressOfReturnAddress(void);
