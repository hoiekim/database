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
#include <openssl/evp.h>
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

/// A certificate is for a name as the other clients read it: by its DNS
/// names and IP addresses alone, never its subject's common name, and a
/// wildcard only as the whole leftmost label (`*.example.test`, not
/// `d*.example.test`). OpenSSL's own defaults allow both.
static inline void hoie_names_as_the_others(SSL *ssl) {
    SSL_set_hostflags(ssl, X509_CHECK_FLAG_NEVER_CHECK_SUBJECT | X509_CHECK_FLAG_NO_PARTIAL_WILDCARDS);
}

/// Each certificate of `tls_ca` ends a chain, an intermediate authority's
/// as well as a root's, as the other clients take them. OpenSSL then
/// takes the server's own certificate for one too, where the file holds
/// it: `endsAtAnAuthority` refuses that chain after the handshake.
static inline int hoie_trust_each_authority(SSL_CTX *context) {
    return X509_VERIFY_PARAM_set_flags(SSL_CTX_get0_param(context), X509_V_FLAG_PARTIAL_CHAIN);
}

/// How many certificates the chain OpenSSL verified holds, the server's
/// first.
static inline int hoie_verified_chain_length(SSL *ssl) {
    STACK_OF(X509) *chain = SSL_get0_verified_chain(ssl);
    return chain == NULL ? 0 : sk_X509_num(chain);
}

/// The certificate at `index` of the chain OpenSSL verified, which the
/// caller does not free; NULL past its end.
static inline X509 *hoie_verified_chain_at(SSL *ssl, int index) {
    STACK_OF(X509) *chain = SSL_get0_verified_chain(ssl);
    return chain == NULL || index < 0 || index >= sk_X509_num(chain) ? NULL : sk_X509_value(chain, index);
}

/// 1 if the certificate `der` (its DER, `length` bytes and nothing more)
/// is signed by its own key, else 0: a certificate of `tls_ca` that names
/// itself as its issuer vouches for itself only so, as the other clients
/// take one. OpenSSL, trusting each certificate of the file as itself,
/// never checks that signature.
static inline int hoie_signs_itself(const unsigned char *der, long length) {
    if (der == NULL || length <= 0) {
        return 0;
    }
    const unsigned char *cursor = der;
    X509 *certificate = d2i_X509(NULL, &cursor, length);
    int signs = 0;
    if (certificate != NULL && cursor == der + length) {
        EVP_PKEY *key = X509_get0_pubkey(certificate);
        signs = key != NULL && X509_verify(certificate, key) == 1;
    }
    X509_free(certificate);
    // A signature that does not verify leaves its reasons queued.
    ERR_clear_error();
    return signs;
}

/// The SHA-256 of the `length` bytes at `bytes`, into the 32 at
/// `digest`: 1, or 0 if OpenSSL cannot make it.
static inline int hoie_sha256(const unsigned char *bytes, size_t length, unsigned char *digest) {
    unsigned int size = 0;
    return EVP_Digest(bytes, length, digest, &size, EVP_sha256(), NULL) == 1 && size == 32;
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
