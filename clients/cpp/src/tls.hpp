// What the library asks of a server's chain over TLS beyond OpenSSL's
// verification. Internal to the library, and only in a build with TLS;
// the tests reach it to ask about chains a server cannot be made to send.

#ifndef HOIE_DATABASE_TLS_HPP
#define HOIE_DATABASE_TLS_HPP

#include <vector>

#include "hoie/database/values.hpp"

namespace hoie::database::detail {

/// What the client asks of a chain beyond OpenSSL's verification, as the
/// Rust client asks it, of the certificates `chain` (in DER, the server's
/// first, the anchor last): 0 if it takes it, else OpenSSL's code for why
/// not.
int chain_refusal(const std::vector<Bytes>& chain);

}  // namespace hoie::database::detail

#endif
