package io.github.hoiekim.database.client;

import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.GeneralSecurityException;
import java.security.cert.CertificateException;
import java.security.cert.CertificateFactory;
import java.security.cert.X509Certificate;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Base64;
import java.util.List;
import java.util.Objects;
import javax.net.ssl.SSLContext;
import javax.net.ssl.SSLEngine;
import javax.net.ssl.TrustManager;
import javax.net.ssl.X509ExtendedTrustManager;

/**
 * How a client that connects over TLS knows the server. A client that asks
 * for TLS always verifies whom it reached: there is no setting that
 * encrypts without verifying, and none that falls back to an open
 * connection, since either would let whoever sits between the two hosts
 * read the password.
 *
 * <p>Immutable: {@code Tls.authority(path).name("db.example.com")} is a new
 * value.
 */
public final class Tls {
    private final String ca;
    private final String certificate;
    private final String name;

    private Tls(String ca, String certificate, String name) {
        this.ca = ca;
        this.certificate = certificate;
        this.name = name;
    }

    /** Verifies the server against the authorities this Java trusts. */
    public static Tls system() {
        return new Tls(null, null, null);
    }

    /**
     * Verifies the server against the authorities in a file of PEM
     * certificates, and no other. Each certificate of the file is taken as
     * the issuer of a certificate of the server's chain: an intermediate
     * authority alone will do, but the server's own certificate will not,
     * unless it is its own issuer. Only the file's CERTIFICATE blocks are
     * read.
     */
    public static Tls authority(String caFile) {
        return new Tls(Objects.requireNonNull(caFile), null, null);
    }

    /**
     * Verifies the server by its presenting exactly the first certificate of
     * a file of PEM certificates, byte for byte, and proving in the
     * handshake that it holds that certificate's key. Nobody else's word is
     * taken, and the certificate's name and dates are not looked at: holding
     * the file is knowing the server. This is how the server's own commands
     * know it, from the file it was started with ({@code DATABASE_TLS_CERT}).
     */
    public static Tls certificate(String certificateFile) {
        return new Tls(null, Objects.requireNonNull(certificateFile), null);
    }

    /**
     * The name the certificate must be for. Without it, the host the client
     * connects to; set it when that is not a name the certificate carries
     * (an address, or a name that only resolves inside a container network).
     * It is looked for only among the certificate's subjectAltName DNS names
     * and addresses, never in its common name; {@code *} stands for one
     * whole leftmost label, and never for an address.
     */
    public Tls name(String name) {
        return new Tls(ca, certificate, Objects.requireNonNull(name));
    }

    /** The file of authorities, or null for the ones this Java trusts or for {@link #certificate()}. */
    public String ca() {
        return ca;
    }

    /** The file whose first certificate the server must present (see {@link #certificate(String)}), or null. */
    public String certificate() {
        return certificate;
    }

    /** The name the certificate must be for, or null for the host. */
    public String name() {
        return name;
    }

    /**
     * What a client's connections are verified against: made once for the
     * client, so the authorities are read once. Only TLS 1.3 is offered,
     * as the server speaks nothing older.
     */
    SSLContext context() {
        String file = ca != null ? ca : certificate;
        try {
            TrustManager trust;
            if (certificate != null) {
                trust = new Exactly(certificate, read(certificate).get(0));
            } else if (ca == null) {
                trust = Verifier.system();
            } else {
                CertificateFactory factory = CertificateFactory.getInstance("X.509");
                List<X509Certificate> authorities = new ArrayList<>();
                for (byte[] der : read(ca)) {
                    authorities.add((X509Certificate) factory.generateCertificate(new ByteArrayInputStream(der)));
                }
                trust = Verifier.authorities(ca, authorities);
            }
            SSLContext context = SSLContext.getInstance("TLSv1.3");
            context.init(null, new TrustManager[] {trust}, null);
            return context;
        } catch (DbException e) {
            throw e;
        } catch (IOException | GeneralSecurityException | RuntimeException e) {
            String where = file == null ? "" : file + ": ";
            throw new DbException(ErrorCode.CONNECTION, "TLS cannot be set up: " + where + e);
        }
    }

    /**
     * The certificates of a PEM file, each as its DER bytes, at least one.
     * Only the file's CERTIFICATE blocks are read, as the Rust client reads
     * them: a private key or anything else beside them is passed over.
     */
    static List<byte[]> read(String file) throws IOException {
        List<byte[]> certificates = new ArrayList<>();
        String label = null;
        StringBuilder body = new StringBuilder();
        for (String line : new String(Files.readAllBytes(Path.of(file)), StandardCharsets.ISO_8859_1).split("\r|\n", -1)) {
            if (line.startsWith("-----BEGIN ")) {
                String rest = line.substring("-----BEGIN ".length()).stripTrailing();
                if (!rest.endsWith("-----") || rest.endsWith("------")) {
                    throw new IOException("a PEM block starts badly: " + line);
                }
                label = rest.substring(0, rest.length() - "-----".length());
                body.setLength(0);
            } else if (label != null && line.startsWith("-----END " + label + "-----")) {
                if (label.equals("CERTIFICATE")) {
                    try {
                        certificates.add(Base64.getMimeDecoder().decode(body.toString()));
                    } catch (IllegalArgumentException e) {
                        throw new IOException("a certificate's base64 cannot be read: " + e.getMessage());
                    }
                }
                label = null;
            } else if (label != null) {
                body.append(line);
            }
        }
        if (label != null) {
            throw new IOException("a PEM block has no end: -----END " + label + "-----");
        }
        if (certificates.isEmpty()) {
            throw new DbException(ErrorCode.CONNECTION, "TLS cannot be set up: " + file + " holds no certificate");
        }
        return certificates;
    }

    /**
     * Takes a certificate for the server's if it is, byte for byte, the one
     * it was given. The handshake still has the server prove it holds that
     * certificate's key; the name it is for and its dates are not looked at.
     */
    private static final class Exactly extends X509ExtendedTrustManager {
        private final String file;
        private final byte[] expected;

        Exactly(String file, byte[] certificate) {
            this.file = file;
            this.expected = certificate;
        }

        private void check(X509Certificate[] chain) throws CertificateException {
            if (chain == null || chain.length == 0 || !Arrays.equals(chain[0].getEncoded(), expected)) {
                throw new CertificateException("the server's certificate is not the one in " + file);
            }
        }

        @Override
        public void checkServerTrusted(X509Certificate[] chain, String authType) throws CertificateException {
            check(chain);
        }

        @Override
        public void checkServerTrusted(X509Certificate[] chain, String authType, Socket socket) throws CertificateException {
            check(chain);
        }

        @Override
        public void checkServerTrusted(X509Certificate[] chain, String authType, SSLEngine engine) throws CertificateException {
            check(chain);
        }

        @Override
        public void checkClientTrusted(X509Certificate[] chain, String authType) throws CertificateException {
            throw new CertificateException("a client's certificate is not taken");
        }

        @Override
        public void checkClientTrusted(X509Certificate[] chain, String authType, Socket socket) throws CertificateException {
            throw new CertificateException("a client's certificate is not taken");
        }

        @Override
        public void checkClientTrusted(X509Certificate[] chain, String authType, SSLEngine engine) throws CertificateException {
            throw new CertificateException("a client's certificate is not taken");
        }

        @Override
        public X509Certificate[] getAcceptedIssuers() {
            return new X509Certificate[0];
        }
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Tls t && Objects.equals(t.ca, ca) && Objects.equals(t.certificate, certificate)
                && Objects.equals(t.name, name);
    }

    @Override
    public int hashCode() {
        return Objects.hash(ca, certificate, name);
    }

    @Override
    public String toString() {
        return certificate != null ? "Tls(certificate=" + certificate + ", name=" + name + ")"
                : "Tls(ca=" + ca + ", name=" + name + ")";
    }
}
