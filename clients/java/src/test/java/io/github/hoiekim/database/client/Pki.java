package io.github.hoiekim.database.client;

import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.cert.CertificateException;
import java.security.cert.CertificateFactory;
import java.security.cert.X509Certificate;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.stream.Stream;

/**
 * Certificates made at test time by openssl, each with exactly the
 * extensions a test names, in a directory of their own that {@link #close}
 * removes: for the rules of the Rust client's verifier (webpki) that the
 * fixtures of {@code protocol/fixtures/tls} do not reach.
 */
final class Pki implements AutoCloseable {
    /** A certificate's file, its key's file, and the certificate. */
    record Cert(String pem, String key, X509Certificate certificate) {}

    private final Path dir;
    private int made;

    Pki() throws IOException {
        dir = Files.createTempDirectory("database-java-pki-");
    }

    /**
     * An authority: a self-signed certificate with basicConstraints CA:TRUE
     * and these extensions besides, in openssl's configuration syntax.
     */
    Cert root(String subject, String... extensions) throws IOException {
        return make(subject, null, true, extensions);
    }

    /** An authority signed by {@code issuer}, with these extensions besides. */
    Cert authority(String subject, Cert issuer, String... extensions) throws IOException {
        return make(subject, issuer, true, extensions);
    }

    /**
     * A server's certificate signed by {@code issuer} (itself where null),
     * for localhost and 127.0.0.1 unless the extensions name another
     * subjectAltName, with no basicConstraints.
     */
    Cert server(String subject, Cert issuer, String... extensions) throws IOException {
        return make(subject, issuer, false, extensions);
    }

    /**
     * Another certificate for {@code original}'s key, with this subject (its
     * own, for the same server's certificate issued again), signed by
     * {@code issuer}.
     */
    Cert again(Cert original, String subject, Cert issuer) throws IOException {
        return make(subject, issuer, Path.of(original.key()), false);
    }

    private Cert make(String subject, Cert issuer, boolean authority, String... extensions) throws IOException {
        return make(subject, issuer, null, authority, extensions);
    }

    private Cert make(String subject, Cert issuer, Path keyOf, boolean authority, String... extensions) throws IOException {
        String name = "c" + made++;
        Path key = keyOf != null ? keyOf : dir.resolve(name + ".key");
        Path pem = dir.resolve(name + ".pem");
        Path config = dir.resolve(name + ".cnf");
        StringBuilder text = new StringBuilder("[req]\ndistinguished_name = dn\n[dn]\n[ext]\n");
        if (authority) {
            text.append("basicConstraints = critical,CA:TRUE\nkeyUsage = critical,keyCertSign,cRLSign\n");
        }
        boolean named = false;
        for (String extension : extensions) {
            named |= extension.startsWith("subjectAltName");
            text.append(extension).append('\n');
        }
        if (!authority && !named) {
            text.append("subjectAltName = DNS:localhost,IP:127.0.0.1\n");
        }
        Files.writeString(config, text);
        if (keyOf == null) {
            openssl("genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", key.toString());
        }
        if (issuer == null) {
            openssl("req", "-new", "-x509", "-key", key.toString(), "-subj", subject, "-days", "30", "-config", config.toString(),
                    "-extensions", "ext", "-out", pem.toString());
        } else {
            Path request = dir.resolve(name + ".csr");
            openssl("req", "-new", "-key", key.toString(), "-subj", subject, "-config", config.toString(), "-out", request.toString());
            openssl("x509", "-req", "-in", request.toString(), "-CA", issuer.pem(), "-CAkey", issuer.key(), "-set_serial",
                    String.valueOf(1000 + made), "-days", "30", "-extfile", config.toString(), "-extensions", "ext", "-out",
                    pem.toString());
        }
        try {
            X509Certificate certificate = (X509Certificate) CertificateFactory.getInstance("X.509")
                    .generateCertificate(new ByteArrayInputStream(Files.readAllBytes(pem)));
            return new Cert(pem.toString(), key.toString(), certificate);
        } catch (CertificateException e) {
            throw new IOException(e);
        }
    }

    /** A file of these certificates' PEM text, one after the other: a chain to serve, or a file of authorities. */
    String file(Cert... certificates) throws IOException {
        Path file = dir.resolve("f" + made++ + ".pem");
        StringBuilder text = new StringBuilder();
        for (Cert certificate : certificates) {
            text.append(Files.readString(Path.of(certificate.pem())));
        }
        Files.writeString(file, text);
        return file.toString();
    }

    private void openssl(String... arguments) throws IOException {
        List<String> command = new ArrayList<>(List.of("openssl"));
        command.addAll(List.of(arguments));
        Process process = new ProcessBuilder(command).redirectErrorStream(true).start();
        String said = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
        try {
            if (process.waitFor() != 0) {
                throw new IOException(String.join(" ", command) + ": " + said);
            }
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new IOException(e);
        }
    }

    @Override
    public void close() throws IOException {
        try (Stream<Path> files = Files.walk(dir)) {
            for (Path file : files.sorted(Comparator.reverseOrder()).toList()) {
                Files.delete(file);
            }
        }
    }
}
