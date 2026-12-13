// The 128-bit integers decimals are made of. GCC and Clang both have them
// on every 64-bit target; `__extension__` keeps `-Wpedantic` from calling
// them out, as ISO C++ does not name them.

#ifndef HOIE_DATABASE_INT128_HPP
#define HOIE_DATABASE_INT128_HPP

namespace hoie::database::detail {

__extension__ typedef __int128 i128;
__extension__ typedef unsigned __int128 u128;

inline constexpr i128 I128_MAX = static_cast<i128>(~static_cast<u128>(0) >> 1);
inline constexpr i128 I128_MIN = -I128_MAX - 1;

}  // namespace hoie::database::detail

#endif
