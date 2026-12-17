// The system's OpenSSL, for TLS on Linux (`TlsOpenSSL.swift`): its
// headers, and functions in place of the macros Swift cannot call.
// OpenSSL 1.1.1 or later, as every supported Linux has; the package
// `libssl-dev` (Debian, Ubuntu) or `openssl-devel` (Fedora, RHEL)
// installs the headers.

#ifndef HOIE_DATABASE_OPENSSL_SHIM_H
#define HOIE_DATABASE_OPENSSL_SHIM_H

#include <openssl/opensslv.h>
#include <openssl/ssl.h>
#include <openssl/err.h>
#include <openssl/bio.h>
#include <openssl/x509.h>
#include <openssl/x509v3.h>
#include <openssl/x509_vfy.h>

/// TLS 1.3 and nothing older, as the other clients speak.
static inline int hoie_tls13_only(SSL_CTX *context) {
    return (int)SSL_CTX_set_min_proto_version(context, TLS1_3_VERSION);
}

/// The name sent in the handshake (SNI), for a server that has several.
static inline int hoie_set_server_name(SSL *ssl, const char *name) {
    return (int)SSL_set_tlsext_host_name(ssl, name);
}

/// The server's certificate, which the caller frees with `X509_free`.
static inline X509 *hoie_peer_certificate(SSL *ssl) {
#if OPENSSL_VERSION_NUMBER >= 0x30000000L
    return SSL_get1_peer_certificate(ssl);
#else
    return SSL_get_peer_certificate(ssl);
#endif
}

#endif
