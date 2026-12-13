package io.github.hoiekim.database.client;

import java.io.IOException;
import java.io.InputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.GeneralSecurityException;
import java.security.KeyStore;
import java.security.cert.Certificate;
import java.security.cert.CertificateFactory;
import java.util.Collection;
import java.util.Objects;
import javax.net.ssl.SSLContext;
import javax.net.ssl.TrustManagerFactory;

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
    private final String name;

    private Tls(String ca, String name) {
        this.ca = ca;
        this.name = name;
    }

    /** Verifies the server against the authorities this Java trusts. */
    public static Tls system() {
        return new Tls(null, null);
    }

    /**
     * Verifies the server against the authorities in a file of PEM
     * certificates, and no other.
     */
    public static Tls authority(String caFile) {
        return new Tls(Objects.requireNonNull(caFile), null);
    }

    /**
     * The name the certificate must be for. Without it, the host the client
     * connects to; set it when that is not a name the certificate carries
     * (an address, or a name that only resolves inside a container network).
     */
    public Tls name(String name) {
        return new Tls(ca, Objects.requireNonNull(name));
    }

    /** The file of authorities, or null for the ones this Java trusts. */
    public String ca() {
        return ca;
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
        try {
            TrustManagerFactory trust = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm());
            if (ca == null) {
                trust.init((KeyStore) null);
            } else {
                KeyStore store = KeyStore.getInstance(KeyStore.getDefaultType());
                store.load(null, null);
                Collection<? extends Certificate> certificates;
                try (InputStream in = Files.newInputStream(Path.of(ca))) {
                    certificates = CertificateFactory.getInstance("X.509").generateCertificates(in);
                }
                if (certificates.isEmpty()) {
                    throw new GeneralSecurityException("no certificate in the file");
                }
                int i = 0;
                for (Certificate certificate : certificates) {
                    store.setCertificateEntry("authority-" + i++, certificate);
                }
                trust.init(store);
            }
            SSLContext context = SSLContext.getInstance("TLSv1.3");
            context.init(null, trust.getTrustManagers(), null);
            return context;
        } catch (IOException | GeneralSecurityException | RuntimeException e) {
            String where = ca == null ? "" : ca + ": ";
            throw new DbException(ErrorCode.CONNECTION, "TLS cannot be set up: " + where + e);
        }
    }

    @Override
    public boolean equals(Object other) {
        return other instanceof Tls t && Objects.equals(t.ca, ca) && Objects.equals(t.name, name);
    }

    @Override
    public int hashCode() {
        return Objects.hash(ca, name);
    }

    @Override
    public String toString() {
        return "Tls(ca=" + ca + ", name=" + name + ")";
    }
}
