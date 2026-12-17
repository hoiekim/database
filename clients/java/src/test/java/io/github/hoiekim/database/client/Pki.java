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
import java.util.Arrays;
import java.util.Comparator;
import java.util.HexFormat;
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
        if (version1 && !ofVersion1(pem)) {
            // OpenSSL 3.5's x509 -req makes version 3 with key identifiers;
            // its req -x509v1 (OpenSSL 3.2 and later) still makes version 1.
            List<String> again = new ArrayList<>(List.of("req", "-x509", "-x509v1", "-config", config.toString(), "-in",
                    dir.resolve(name + ".csr").toString(), "-days", "30"));
            again.addAll(issuer == null ? List.of("-key", key.toString())
                    : List.of("-CA", issuer.pem(), "-CAkey", issuer.key(), "-set_serial", String.valueOf(1000 + made[0])));
            again.addAll(signing);
            again.addAll(List.of("-out", pem.toString()));
            openssl(again.toArray(String[]::new));
            if (!ofVersion1(pem)) {
                throw new IOException(pem + " is not of version 1");
            }
        }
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

    /**
     * {@code original} with this subjectPublicKeyInfo in place of its own,
     * signed again by {@code issuer} (an EC authority, which signed the
     * original), with the original's key: a certificate whose key openssl
     * would not write, as the same key written otherwise.
     */
    Cert resigned(Cert original, byte[] info, Cert issuer) throws IOException {
        try {
            byte[] der = withKey(original.certificate().getEncoded(), info);
            int[] whole = at(der, 0);
            int[] tbs = at(der, whole[1]);
            int[] algorithm = at(der, tbs[2]);
            String pem = Files.readString(Path.of(issuer.key())).replaceAll("-----[A-Z ]+-----|\\s", "");
            java.security.Signature signer = java.security.Signature.getInstance("SHA256withECDSA");
            signer.initSign(java.security.KeyFactory.getInstance("EC")
                    .generatePrivate(new java.security.spec.PKCS8EncodedKeySpec(java.util.Base64.getDecoder().decode(pem))));
            signer.update(der, tbs[0], tbs[2] - tbs[0]);
            byte[] signed = der(0x30, Arrays.copyOfRange(der, tbs[0], algorithm[2]), der(0x03, new byte[] {0}, signer.sign()));
            Path file = dir.resolve("c" + made[0]++ + ".pem");
            String base64 = java.util.Base64.getMimeEncoder(64, new byte[] {'\n'}).encodeToString(signed);
            Files.writeString(file, "-----BEGIN CERTIFICATE-----\n" + base64 + "\n-----END CERTIFICATE-----\n");
            X509Certificate certificate = (X509Certificate) CertificateFactory.getInstance("X.509")
                    .generateCertificate(new ByteArrayInputStream(signed));
            return new Cert(file.toString(), original.key(), certificate);
        } catch (java.security.GeneralSecurityException e) {
            throw new IOException(e);
        }
    }

    /** A certificate's DER with this subjectPublicKeyInfo in place of its own, its signature as it was. */
    static byte[] withKey(byte[] der, byte[] info) {
        int[] whole = at(der, 0);
        int[] tbs = at(der, whole[1]);
        int i = tbs[1];
        if ((der[i] & 0xff) == 0xa0) {
            i = at(der, i)[2];
        }
        // serialNumber, signature, issuer, validity, subject
        for (int n = 0; n < 5; n++) {
            i = at(der, i)[2];
        }
        int[] key = at(der, i);
        byte[] body = concat(Arrays.copyOfRange(der, tbs[1], key[0]), info, Arrays.copyOfRange(der, key[2], tbs[2]));
        return der(0x30, der(0x30, body), Arrays.copyOfRange(der, tbs[2], whole[2]));
    }

    /** An RSA certificate's subjectPublicKeyInfo, its exponent written with a needless leading 0x00. */
    static byte[] needlessZero(X509Certificate certificate) {
        java.security.interfaces.RSAPublicKey key = (java.security.interfaces.RSAPublicKey) certificate.getPublicKey();
        byte[] exponent = key.getPublicExponent().toByteArray();
        byte[] rsa = der(0x30, der(0x02, key.getModulus().toByteArray()), der(0x02, new byte[] {0}, exponent));
        return der(0x30, HexFormat.of().parseHex("300d06092a864886f70d0101010500"), der(0x03, new byte[] {0}, rsa));
    }

    /** The DER element at {@code i}: where its tag, its content and its end are. */
    private static int[] at(byte[] der, int i) {
        int length = der[i + 1] & 0xff;
        int start = i + 2;
        if (length >= 0x80) {
            int count = length & 0x7f;
            length = 0;
            for (int n = 0; n < count; n++) {
                length = (length << 8) | (der[start++] & 0xff);
            }
        }
        return new int[] {i, start, start + length};
    }

    /** A DER element of this tag around these contents. */
    static byte[] der(int tag, byte[]... contents) {
        byte[] content = concat(contents);
        int n = content.length;
        byte[] length = n < 0x80 ? new byte[] {(byte) n}
                : n < 0x100 ? new byte[] {(byte) 0x81, (byte) n} : new byte[] {(byte) 0x82, (byte) (n >> 8), (byte) n};
        return concat(new byte[] {(byte) tag}, length, content);
    }

    private static byte[] concat(byte[]... parts) {
        java.io.ByteArrayOutputStream out = new java.io.ByteArrayOutputStream();
        for (byte[] part : parts) {
            out.writeBytes(part);
        }
        return out.toByteArray();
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

    /** Whether openssl reads the certificate at {@code pem} as one of version 1. */
    private static boolean ofVersion1(Path pem) throws IOException {
        Process process = new ProcessBuilder("openssl", "x509", "-in", pem.toString(), "-noout", "-text").redirectErrorStream(true).start();
        String said = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8);
        try {
            if (process.waitFor() != 0) {
                throw new IOException("openssl x509 -in " + pem + ": " + said);
            }
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            throw new IOException(e);
        }
        return said.contains("Version: 1 (0x0)");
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
