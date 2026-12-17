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
    /** How many files are made in the directory, shared with the views of {@link #key} and the others. */
    private final int[] made;
    /** genpkey's arguments for a new certificate's key. */
    private final List<String> key;
    /** The signing command's arguments besides, such as its digest. */
    private final List<String> signing;
    /** Whether a certificate is made of version 1, without extensions. */
    private final boolean version1;
    /** How a new EC key's point is written (openssl ec's -conv_form), or null as genpkey writes it. */
    private final String point;

    Pki() throws IOException {
        this(Files.createTempDirectory("database-java-pki-"), new int[1],
                List.of("-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256"), List.of(), false, null);
    }

    private Pki(Path dir, int[] made, List<String> key, List<String> signing, boolean version1, String point) {
        this.dir = dir;
        this.made = made;
        this.key = key;
        this.signing = signing;
        this.version1 = version1;
        this.point = point;
    }

    /**
     * Makes certificates with keys of these genpkey arguments, in place of
     * P-256 ones: {@code key("RSA", "rsa_keygen_bits:1024")}.
     */
    Pki key(String algorithm, String... options) {
        List<String> arguments = new ArrayList<>(List.of("-algorithm", algorithm));
        for (String option : options) {
            arguments.addAll(List.of("-pkeyopt", option));
        }
        return new Pki(dir, made, arguments, signing, version1, point);
    }

    /** Signs certificates with these arguments to openssl besides: {@code signed("-sha1")}. */
    Pki signed(String... arguments) {
        return new Pki(dir, made, key, List.of(arguments), version1, point);
    }

    /** Makes certificates of version 1, which carry no extension. */
    Pki version1() {
        return new Pki(dir, made, key, signing, true, point);
    }

    /**
     * Makes certificates whose EC key's point is written {@code compressed}
     * or {@code hybrid}: certificates the JVM cannot read, whose
     * {@link Cert#certificate} is null.
     */
    Pki point(String form) {
        return new Pki(dir, made, key, signing, version1, form);
    }

    /**
     * An authority: a self-signed certificate with basicConstraints CA:TRUE
     * (unless the extensions give it) and these extensions besides, in
     * openssl's configuration syntax.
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
        String name = "c" + made[0]++;
        Path key = keyOf != null ? keyOf : dir.resolve(name + ".key");
        Path pem = dir.resolve(name + ".pem");
        Path config = dir.resolve(name + ".cnf");
        StringBuilder text = new StringBuilder("[req]\ndistinguished_name = dn\n[dn]\n[ext]\n");
        if (authority) {
            // Unless the extensions give their own (a pathlen).
            if (Stream.of(extensions).noneMatch(extension -> extension.startsWith("basicConstraints"))) {
                text.append("basicConstraints = critical,CA:TRUE\n");
            }
            text.append("keyUsage = critical,keyCertSign,cRLSign\n");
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
            List<String> generate = new ArrayList<>(List.of("genpkey"));
            generate.addAll(this.key);
            generate.addAll(List.of("-out", key.toString()));
            openssl(generate.toArray(String[]::new));
            if (point != null) {
                Path generated = dir.resolve(name + ".generated.key");
                Files.move(key, generated);
                openssl("ec", "-in", generated.toString(), "-conv_form", point, "-out", key.toString());
            }
        }
        List<String> sign;
        if (issuer == null && !version1) {
            sign = new ArrayList<>(List.of("req", "-new", "-x509", "-key", key.toString(), "-subj", subject, "-days", "30", "-config",
                    config.toString(), "-extensions", "ext"));
        } else {
            Path request = dir.resolve(name + ".csr");
            openssl("req", "-new", "-key", key.toString(), "-subj", subject, "-config", config.toString(), "-out", request.toString());
            sign = new ArrayList<>(List.of("x509", "-req", "-in", request.toString(), "-days", "30"));
            sign.addAll(issuer == null ? List.of("-signkey", key.toString())
                    : List.of("-CA", issuer.pem(), "-CAkey", issuer.key(), "-set_serial", String.valueOf(1000 + made[0])));
            if (!version1) {
                sign.addAll(List.of("-extfile", config.toString(), "-extensions", "ext"));
            }
        }
        sign.addAll(signing);
        sign.addAll(List.of("-out", pem.toString()));
        openssl(sign.toArray(String[]::new));
        try {
            X509Certificate certificate = (X509Certificate) CertificateFactory.getInstance("X.509")
                    .generateCertificate(new ByteArrayInputStream(Files.readAllBytes(pem)));
            return new Cert(pem.toString(), key.toString(), certificate);
        } catch (CertificateException e) {
            if (point != null) {
                return new Cert(pem.toString(), key.toString(), null);
            }
            throw new IOException(e);
        }
    }

    /** A file of these certificates' PEM text, one after the other: a chain to serve, or a file of authorities. */
    String file(Cert... certificates) throws IOException {
        Path file = dir.resolve("f" + made[0]++ + ".pem");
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
