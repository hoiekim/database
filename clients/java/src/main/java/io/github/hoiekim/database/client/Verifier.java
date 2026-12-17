package io.github.hoiekim.database.client;

import java.net.InetAddress;
import java.net.Socket;
import java.net.UnknownHostException;
import java.nio.charset.StandardCharsets;
import java.security.GeneralSecurityException;
import java.security.KeyStore;
import java.security.cert.CertPathValidatorException;
import java.security.cert.CertificateException;
import java.security.cert.PKIXBuilderParameters;
import java.security.cert.PKIXCertPathChecker;
import java.security.cert.TrustAnchor;
import java.security.cert.X509Certificate;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.HashSet;
import java.util.HexFormat;
import java.util.List;
import java.util.Set;
import javax.net.ssl.CertPathTrustManagerParameters;
import javax.net.ssl.SSLEngine;
import javax.net.ssl.SSLSession;
import javax.net.ssl.SSLSocket;
import javax.net.ssl.TrustManager;
import javax.net.ssl.TrustManagerFactory;
import javax.net.ssl.X509ExtendedTrustManager;
import javax.net.ssl.X509TrustManager;

/**
 * Verifies the server's certificate against authorities, as the Rust client
 * does: an authority vouches for it, and it is for the name the client
 * connects by. The JVM's PKIX check says whether an authority vouches, with
 * what webpki (the Rust client's verifier) asks besides of every certificate
 * below the authority (see {@link #asked}) and the nameConstraints of the
 * authority and of each certificate above. What the certificate is for is
 * then read here, from its subjectAltName alone, as the Rust client reads
 * it, and not as Java's "HTTPS" check does (which also takes the common name
 * and a wildcard inside a label).
 *
 * <p>The authorities, a file's or the JVM's, are taken only as issuers of the
 * server's certificate: the server's own certificate among them is not taken
 * for itself, unless it is its own issuer.
 */
final class Verifier extends X509ExtendedTrustManager {
    private final X509ExtendedTrustManager all;
    /** The authorities: the file's, or the JVM's. */
    private final List<X509Certificate> authorities;
    /** The authorities again, of which the server's own certificate is dropped (see {@link #over}). */
    private final List<X509Certificate> file;
    /** Where the authorities are, to say so. */
    private final String path;

    /** Against the JVM's authorities. */
    static Verifier system() throws GeneralSecurityException, java.io.IOException {
        TrustManagerFactory factory = TrustManagerFactory.getInstance("PKIX");
        factory.init((KeyStore) null);
        List<X509Certificate> authorities = null;
        for (TrustManager manager : factory.getTrustManagers()) {
            if (manager instanceof X509TrustManager jvm) {
                authorities = List.of(jvm.getAcceptedIssuers());
                break;
            }
        }
        if (authorities == null) {
            throw new GeneralSecurityException("this Java has no PKIX trust manager");
        }
        return new Verifier(pkix(authorities), authorities, authorities, "the JVM's trust store");
    }

    /** Against the certificates of a file, at least one. */
    static Verifier authorities(String path, List<X509Certificate> file) throws GeneralSecurityException, java.io.IOException {
        return new Verifier(pkix(file), List.copyOf(file), List.copyOf(file), path);
    }

    private Verifier(X509ExtendedTrustManager all, List<X509Certificate> authorities, List<X509Certificate> file, String path) {
        this.all = all;
        this.authorities = authorities;
        this.file = file;
        this.path = path;
    }

    /**
     * The JVM's PKIX check over these authorities, which also asks every
     * certificate below the authority what webpki asks (see {@link Below}).
     */
    private static X509ExtendedTrustManager pkix(List<X509Certificate> authorities) throws GeneralSecurityException {
        Set<TrustAnchor> anchors = new HashSet<>();
        for (X509Certificate authority : authorities) {
            anchors.add(new TrustAnchor(authority, null));
        }
        PKIXBuilderParameters parameters = new PKIXBuilderParameters(anchors, null);
        // As the JVM's own trust manager does: no certificate is looked up
        // to be revoked (nor does the Rust client look), unless this Java
        // is told to look with -Dcom.sun.net.ssl.checkRevocation=true.
        parameters.setRevocationEnabled(Boolean.getBoolean("com.sun.net.ssl.checkRevocation"));
        // Where the JVM builds the path itself (a chain served out of
        // order), it takes at most five authorities below the trusted one,
        // not counting self-issued ones; Below counts as webpki does.
        parameters.setMaxPathLength(-1);
        parameters.addCertPathChecker(new Below(List.copyOf(authorities)));
        TrustManagerFactory factory = TrustManagerFactory.getInstance("PKIX");
        factory.init(new CertPathTrustManagerParameters(parameters));
        for (TrustManager manager : factory.getTrustManagers()) {
            if (manager instanceof X509ExtendedTrustManager extended) {
                return extended;
            }
        }
        throw new GeneralSecurityException("this Java has no PKIX trust manager");
    }

    /**
     * The check that takes the authorities only as issuers: where the
     * server's certificate is itself among them, the others. The JVM would
     * take a certificate it trusts for itself.
     */
    X509ExtendedTrustManager over(X509Certificate[] chain) throws CertificateException {
        if (chain == null || chain.length == 0) {
            throw new CertificateException("the server presented no certificate");
        }
        X509Certificate server = chain[0];
        if (selfIssued(server)) {
            return all;
        }
        byte[] encoded = server.getEncoded();
        List<X509Certificate> others = new ArrayList<>();
        for (X509Certificate certificate : file) {
            if (!Arrays.equals(certificate.getEncoded(), encoded)) {
                others.add(certificate);
            }
        }
        if (others.size() == file.size()) {
            return all;
        }
        if (others.isEmpty()) {
            throw new CertificateException("the server's certificate is in " + path
                    + " itself, which holds no authority that signed it: a certificate of the file is taken only as the issuer of the server's");
        }
        try {
            return pkix(others);
        } catch (GeneralSecurityException e) {
            throw new CertificateException(e);
        }
    }

    /** Whether a certificate is its own issuer: named so, and signed by its own key. */
    private static boolean selfIssued(X509Certificate certificate) {
        if (!certificate.getSubjectX500Principal().equals(certificate.getIssuerX500Principal())) {
            return false;
        }
        try {
            certificate.verify(certificate.getPublicKey());
            return true;
        } catch (GeneralSecurityException e) {
            return false;
        }
    }

    /** The authorities of this subject and key that signed a certificate. */
    private static List<X509Certificate> issuersOf(X509Certificate certificate, List<X509Certificate> authorities) {
        List<X509Certificate> issuers = new ArrayList<>();
        for (X509Certificate authority : authorities) {
            if (authority.getSubjectX500Principal().equals(certificate.getIssuerX500Principal())) {
                try {
                    certificate.verify(authority.getPublicKey());
                    issuers.add(authority);
                } catch (GeneralSecurityException e) {
                    // Another authority of the same name.
                }
            }
        }
        return issuers;
    }

    /**
     * What webpki asks of every certificate below the authority that the
     * JVM's PKIX check does not: what {@link #asked} asks, of it and of the
     * authority's key; and that its names are within the nameConstraints of
     * the authority (which the JVM passes over) and of every certificate
     * above it; and that no more than six authorities stand between the
     * trusted one and the server's certificate (webpki's MAX_SUB_CA_COUNT),
     * self-issued ones counted. The JVM runs it over the path from the
     * certificate the authority signed down to the server's; where the
     * server's certificate is itself the authority, it is not run, and
     * {@link #endEntity} asks.
     */
    static final class Below extends PKIXCertPathChecker {
        /** The most authorities webpki takes between the trusted one and the server's certificate. */
        static final int BETWEEN = 6;
        private final List<X509Certificate> authorities;
        /** The nameConstraints over the next certificate, each with whose they are. */
        private List<Object[]> constraints;
        /** How many certificates of the path have been checked. */
        private int checked;

        Below(List<X509Certificate> authorities) {
            this.authorities = authorities;
        }

        @Override
        public void init(boolean forward) throws CertPathValidatorException {
            if (forward) {
                throw new CertPathValidatorException("the path is checked from its authority down");
            }
            constraints = null;
            checked = 0;
        }

        @Override
        public boolean isForwardCheckingSupported() {
            return false;
        }

        @Override
        public Set<String> getSupportedExtensions() {
            return null;
        }

        @Override
        public void check(java.security.cert.Certificate given, Collection<String> unresolved) throws CertPathValidatorException {
            X509Certificate certificate = (X509Certificate) given;
            // The path is the authorities below the trusted one, then the server's certificate.
            if (++checked > BETWEEN + 1) {
                throw new CertPathValidatorException("the server's chain has more than " + BETWEEN
                        + " authorities between the trusted one and the server's certificate: the Rust client takes at most " + BETWEEN);
            }
            try {
                if (constraints == null) {
                    constraints = new ArrayList<>();
                    // Every authority that could have signed it, if more
                    // than one: each one's key is asked, and each one's
                    // constraints hold.
                    for (X509Certificate authority : issuersOf(certificate, authorities)) {
                        key(authority, "the authority " + authority.getSubjectX500Principal().getName());
                        constrains(authority, constraints);
                    }
                }
                for (Object[] over : constraints) {
                    within(certificate, (byte[]) over[0], (String) over[1]);
                }
                asked(certificate, "the certificate " + certificate.getSubjectX500Principal().getName() + " in the server's chain");
                constrains(certificate, constraints);
            } catch (CertificateException e) {
                throw new CertPathValidatorException(e.getMessage(), e);
            }
        }

        @Override
        public Below clone() {
            return (Below) super.clone();
        }
    }

    private static final String EXTENDED_KEY_USAGE = "2.5.29.37";
    private static final String NAME_CONSTRAINTS = "2.5.29.30";
    private static final String SERVER_AUTH = "1.3.6.1.5.5.7.3.1";
    /** serverAuth's OBJECT IDENTIFIER, as DER encodes its content. */
    private static final byte[] SERVER_AUTH_DER = {0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01};

    /**
     * What webpki asks of the server's own certificate whatever vouched for
     * it: that it is in its dates, what {@link #asked} asks, that it is no
     * authority's (basicConstraints CA:TRUE), and, where it is itself an
     * authority (a self-signed one, in tls_ca or the JVM's), that its names
     * are within its own nameConstraints. The JVM's PKIX check asks none of
     * these of a certificate it trusts for itself, and not all of them of
     * one it does not.
     */
    void endEntity(X509Certificate server) throws CertificateException {
        server.checkValidity();
        asked(server, "the server's certificate");
        if (server.getBasicConstraints() != -1) {
            throw new CertificateException("the server's certificate is an authority's (basicConstraints CA:TRUE), not a server's");
        }
        if (selfIssued(server)) {
            for (X509Certificate authority : issuersOf(server, authorities)) {
                List<Object[]> constraints = new ArrayList<>();
                constrains(authority, constraints);
                for (Object[] over : constraints) {
                    within(server, (byte[]) over[0], (String) over[1]);
                }
            }
        }
    }

    /**
     * That an extendedKeyUsage, where the certificate has one, names
     * serverAuth, as webpki asks: neither anyExtendedKeyUsage nor an empty
     * one will do.
     */
    static void usage(X509Certificate certificate, String which) throws CertificateException {
        byte[] value = certificate.getExtensionValue(EXTENDED_KEY_USAGE);
        if (value == null) {
            return;
        }
        int[] octets = element(value, 0, value.length, 0x04, "extendedKeyUsage");
        int[] usages = element(value, octets[0], octets[1], 0x30, "extendedKeyUsage");
        if (usages[1] != octets[1]) {
            throw new CertificateException("the certificate's extendedKeyUsage is malformed");
        }
        if (usages[0] == usages[1]) {
            throw new CertificateException(which + " is not for a TLS server: its extendedKeyUsage is empty");
        }
        List<String> named = new ArrayList<>();
        for (int at = usages[0]; at < usages[1];) {
            int[] usage = element(value, at, usages[1], 0x06, "extendedKeyUsage");
            if (Arrays.equals(Arrays.copyOfRange(value, usage[0], usage[1]), SERVER_AUTH_DER)) {
                return;
            }
            named.add(oid(value, usage[0], usage[1]));
            at = usage[1];
        }
        throw new CertificateException(which + " is not for a TLS server: its extendedKeyUsage is "
                + String.join(", ", named) + ", without serverAuth (" + SERVER_AUTH + ")");
    }

    /** The extensions webpki reads, the only ones it takes marked critical. */
    private static final Set<String> READ = Set.of("2.5.29.15", "2.5.29.17", "2.5.29.19", NAME_CONSTRAINTS, "2.5.29.31",
            EXTENDED_KEY_USAGE);

    /**
     * The signature algorithms webpki takes with rustls's ring provider, as
     * the content of their AlgorithmIdentifier is written, byte for byte
     * (rustls-pki-types' alg_id): RSA PKCS#1 with SHA-256, -384 or -512
     * (with NULL parameters or none), RSASSA-PSS with SHA-256, -384 or -512
     * (MGF1 of the same hash, a salt as long as the hash), ECDSA with
     * SHA-256 or -384, and Ed25519.
     */
    private static final Set<String> SIGNATURES = Set.of(
            "06092a864886f70d01010b0500", "06092a864886f70d01010c0500", "06092a864886f70d01010d0500",
            "06092a864886f70d01010b", "06092a864886f70d01010c", "06092a864886f70d01010d",
            "06092a864886f70d01010a3034a00f300d06096086480165030402010500a11c301a06092a864886f70d010108300d06096086480165030402010500a203020120",
            "06092a864886f70d01010a3034a00f300d06096086480165030402020500a11c301a06092a864886f70d010108300d06096086480165030402020500a203020130",
            "06092a864886f70d01010a3034a00f300d06096086480165030402030500a11c301a06092a864886f70d010108300d06096086480165030402030500a203020140",
            "06082a8648ce3d040302", "06082a8648ce3d040303", "06032b6570");
    /** RSA's key, as its AlgorithmIdentifier's content is written. */
    private static final String RSA = "06092a864886f70d0101010500";
    /** The other keys webpki takes, so written: EC on P-256 or P-384, and Ed25519. */
    private static final Set<String> KEYS = Set.of(RSA, "06072a8648ce3d020106082a8648ce3d030107", "06072a8648ce3d020106052b81040022",
            "06032b6570");

    /**
     * What webpki asks of every certificate below the authority, the
     * server's own included, and of a self-signed one that is its own
     * authority, that the JVM's PKIX check asks of none or not as webpki
     * does: that it is of version 3; that it marks critical no extension
     * but those webpki reads; that an extendedKeyUsage, where it has one,
     * names serverAuth itself ({@link #usage}); that it is signed by an
     * algorithm webpki takes; and that its key is one webpki takes
     * ({@link #key}). The JVM takes version 1, any critical extension it
     * reads itself (certificatePolicies), Server Gated Cryptography and
     * anyExtendedKeyUsage for serverAuth, SHA-1 and other digests under an
     * authority of one's own, and RSA keys of 1024 bits and EC keys on other
     * curves.
     */
    static void asked(X509Certificate certificate, String which) throws CertificateException {
        if (certificate.getVersion() != 3) {
            throw new CertificateException(which + " is of version " + certificate.getVersion() + ": only version 3 is taken");
        }
        Set<String> critical = certificate.getCriticalExtensionOIDs();
        if (critical != null) {
            for (String extension : critical) {
                if (!READ.contains(extension)) {
                    throw new CertificateException(which + " marks critical an extension the Rust client does not read: " + extension);
                }
            }
        }
        usage(certificate, which);
        if (!SIGNATURES.contains(HexFormat.of().formatHex(algorithms(certificate)[0]))) {
            throw new CertificateException(which + " is signed with " + certificate.getSigAlgName()
                    + (certificate.getSigAlgOID().equals("1.2.840.113549.1.1.10") ? " of parameters" : "")
                    + " the Rust client does not take");
        }
        key(certificate, which);
    }

    /**
     * The SHA-256 of the SubjectPublicKeyInfos webpki refuses wherever they
     * stand in a chain, the trusted authority included (its
     * DISTRUSTED_SPKIS: eMudhra's G3 authorities).
     */
    private static final Set<String> DISTRUSTED = Set.of(
            "ebed6475c2c2d80fcb199f3fe8dd6e6b3ce60b77eb15d4e42c3dec0c6f5b5105",
            "49dd353dc2b919a3770645117d0e60c16115e7d1bc259eefe734b00ea434fe5f",
            "e0254c7fcdc265e2f0f8a428dabb75ab4ae039b4872d62f5ee57f0877d5a8a41",
            "5c0660a2b164910d8ff589c18e14552e9e0ec237dcefe2cb736d41a4811f81a0",
            "ec4ffa1ad0ac88081314b7aaffef6a91f97cd57291bb5ba686c5415f5eb4f6b6",
            "92c063d67e8f14db71d288e11266ffdaf69cbf115f7bab14f3bc2f68d25e0e30",
            "43bffa19d6ef651451f6841e019931e96f6f2eaeff28ab4b6f1ce4576de2717b",
            "63ecefee431d49523bc1136c4e72d0206a477086caf606cd5cf025686c109cf8");

    /**
     * That a certificate's key is one webpki takes, to verify a signature
     * with: none it distrusts ({@link #DISTRUSTED}); RSA of 2048 to 8192 bits
     * with an odd exponent of 3 to 2^33-1, both written as ring reads them
     * ({@link #integers}); EC on P-256 or P-384; or Ed25519. (An EC point
     * that is not uncompressed, which ring refuses too, the JVM does not
     * read at all.)
     */
    static void key(X509Certificate certificate, String which) throws CertificateException {
        byte[][] read = algorithms(certificate);
        try {
            byte[] digest = java.security.MessageDigest.getInstance("SHA-256").digest(read[2]);
            if (DISTRUSTED.contains(HexFormat.of().formatHex(digest))) {
                throw new CertificateException(which + " has a key the Rust client distrusts (one of eMudhra's G3 authorities)");
            }
        } catch (java.security.NoSuchAlgorithmException e) {
            throw new CertificateException(e);
        }
        String algorithm = HexFormat.of().formatHex(read[1]);
        java.security.PublicKey key = certificate.getPublicKey();
        if (!KEYS.contains(algorithm)) {
            String curve = key instanceof java.security.interfaces.ECPublicKey ec ? " on " + ec.getParams() : "";
            throw new CertificateException(which + " has a key the Rust client does not take: " + key.getAlgorithm() + curve);
        }
        if (algorithm.equals(RSA) && key instanceof java.security.interfaces.RSAPublicKey rsa) {
            integers(read[2], which);
            if (rsa.getModulus().bitLength() < 2048 || rsa.getModulus().bitLength() > 8192) {
                throw new CertificateException(which + " has an RSA key of " + rsa.getModulus().bitLength()
                        + " bits: the Rust client takes 2048 to 8192");
            }
            java.math.BigInteger exponent = rsa.getPublicExponent();
            if (!exponent.testBit(0) || exponent.compareTo(java.math.BigInteger.valueOf(3)) < 0 || exponent.bitLength() > 33) {
                throw new CertificateException(which + " has an RSA key of exponent " + exponent
                        + ": the Rust client takes an odd one of 3 to 2^33-1");
            }
        }
    }

    /**
     * That an RSA SubjectPublicKeyInfo writes its modulus and exponent as
     * ring reads them: DER INTEGERs, not empty, not negative, and without a
     * needless leading zero. The JVM reads all of these.
     */
    private static void integers(byte[] info, String which) throws CertificateException {
        String what = "key";
        int[] whole = element(info, 0, info.length, 0x30, what);
        int[] bits = element(info, element(info, whole[0], whole[1], 0x30, what)[1], whole[1], 0x03, what);
        int[] key = element(info, bits[0] + 1, bits[1], 0x30, what);
        int at = key[0];
        for (String part : List.of("modulus", "exponent")) {
            int[] integer = element(info, at, key[1], 0x02, what);
            int length = integer[1] - integer[0];
            boolean needless = length > 1 && info[integer[0]] == 0 && (info[integer[0] + 1] & 0x80) == 0;
            if (length == 0 || (info[integer[0]] & 0x80) != 0 || needless) {
                throw new CertificateException(which + " writes its RSA key's " + part
                        + " as no DER INTEGER the Rust client reads (empty, negative, or with a needless leading zero)");
            }
            at = integer[1];
        }
    }

    /**
     * A certificate's signatureAlgorithm and the algorithm of its
     * subjectPublicKeyInfo, each the content of its AlgorithmIdentifier as
     * the certificate writes it, and the whole subjectPublicKeyInfo.
     */
    private static byte[][] algorithms(X509Certificate certificate) throws CertificateException {
        byte[] der = certificate.getEncoded();
        String what = "encoding";
        int[] whole = element(der, 0, der.length, 0x30, what);
        int[] tbs = element(der, whole[0], whole[1], 0x30, what);
        int[] signature = element(der, tbs[1], whole[1], 0x30, what);
        int at = tbs[0];
        if ((der[at] & 0xff) == 0xa0) {
            at = element(der, at, tbs[1], 0xa0, what)[1];
        }
        // serialNumber, signature, issuer, validity, subject
        for (int i = 0; i < 5; i++) {
            at = element(der, at, tbs[1], -1, what)[1];
        }
        int[] info = element(der, at, tbs[1], 0x30, what);
        int[] key = element(der, info[0], info[1], 0x30, what);
        return new byte[][] {Arrays.copyOfRange(der, signature[0], signature[1]), Arrays.copyOfRange(der, key[0], key[1]),
                Arrays.copyOfRange(der, at, info[1])};
    }

    /** An OBJECT IDENTIFIER's content, in dotted form. */
    private static String oid(byte[] der, int start, int end) {
        StringBuilder out = new StringBuilder();
        long arc = 0;
        boolean first = true;
        for (int i = start; i < end; i++) {
            arc = (arc << 7) | (der[i] & 0x7f);
            if ((der[i] & 0x80) == 0) {
                if (first) {
                    long top = Math.min(arc / 40, 2);
                    out.append(top).append('.').append(arc - top * 40);
                    first = false;
                } else {
                    out.append('.').append(arc);
                }
                arc = 0;
            }
        }
        return out.toString();
    }

    private static void name(X509Certificate[] chain, SSLSession session) throws CertificateException {
        String name = session == null ? null : session.getPeerHost();
        if (name == null) {
            throw new CertificateException("no name to verify the server's certificate against");
        }
        if (!isFor(chain[0], name)) {
            throw new CertificateException("the server's certificate is not for " + name
                    + ": it is for " + String.join(", ", presented(chain[0])));
        }
    }

    @Override
    public void checkServerTrusted(X509Certificate[] chain, String authType, Socket socket) throws CertificateException {
        over(chain).checkServerTrusted(chain, authType, socket);
        endEntity(chain[0]);
        name(chain, socket instanceof SSLSocket ssl ? ssl.getHandshakeSession() : null);
    }

    @Override
    public void checkServerTrusted(X509Certificate[] chain, String authType, SSLEngine engine) throws CertificateException {
        over(chain).checkServerTrusted(chain, authType, engine);
        endEntity(chain[0]);
        name(chain, engine == null ? null : engine.getHandshakeSession());
    }

    @Override
    public void checkServerTrusted(X509Certificate[] chain, String authType) throws CertificateException {
        // Without a connection there is no name to verify the certificate against.
        name(chain, null);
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
        return all.getAcceptedIssuers();
    }

    // -------------------------------------------- what a certificate is for

    private static final String SUBJECT_ALT_NAME = "2.5.29.17";
    private static final int DNS_NAME = 0x82;
    private static final int IP_ADDRESS = 0x87;

    /**
     * Whether the certificate is for the name (a DNS name or an address), as
     * webpki decides: only its subjectAltName's DNS names and addresses are
     * read, never the common name; DNS names match without regard to case,
     * and {@code *} only as a whole leftmost label, standing for exactly one
     * label, followed by at least two more; an address matches only an
     * address entry, byte for byte.
     */
    static boolean isFor(X509Certificate certificate, String name) throws CertificateException {
        byte[] reference = name.getBytes(StandardCharsets.UTF_8);
        byte[] address = validDnsId(reference, IdRole.REFERENCE, false) ? null : address(name);
        for (byte[][] entry : subjectAltNames(certificate)) {
            int tag = entry[0][0] & 0xff;
            if (address != null ? tag == IP_ADDRESS && Arrays.equals(entry[1], address)
                    : tag == DNS_NAME && dnsMatches(entry[1], reference)) {
                return true;
            }
        }
        return false;
    }

    /** The certificate's names, to say what it is for. */
    private static List<String> presented(X509Certificate certificate) throws CertificateException {
        List<String> names = new ArrayList<>();
        for (byte[][] entry : subjectAltNames(certificate)) {
            int tag = entry[0][0] & 0xff;
            if (tag == DNS_NAME) {
                names.add("DNS:" + new String(entry[1], StandardCharsets.ISO_8859_1));
            } else if (tag == IP_ADDRESS) {
                try {
                    names.add("IP:" + (entry[1].length == 16 || entry[1].length == 4
                            ? InetAddress.getByAddress(entry[1]).getHostAddress() : "?"));
                } catch (UnknownHostException e) {
                    names.add("IP:?");
                }
            }
        }
        if (names.isEmpty()) {
            names.add("no name in a subjectAltName");
        }
        return names;
    }

    /** The subjectAltName's entries, each its tag and its content; none without the extension. */
    private static List<byte[][]> subjectAltNames(X509Certificate certificate) throws CertificateException {
        byte[] value = certificate.getExtensionValue(SUBJECT_ALT_NAME);
        List<byte[][]> entries = new ArrayList<>();
        if (value == null) {
            return entries;
        }
        int[] octets = element(value, 0, value.length, 0x04, "subjectAltName");
        int[] names = element(value, octets[0], octets[1], 0x30, "subjectAltName");
        if (octets[1] != names[1]) {
            throw new CertificateException("the certificate's subjectAltName is malformed");
        }
        int at = names[0];
        while (at < names[1]) {
            int[] entry = element(value, at, names[1], -1, "subjectAltName");
            entries.add(new byte[][] {{value[at]}, Arrays.copyOfRange(value, entry[0], entry[1])});
            at = entry[1];
        }
        return entries;
    }

    /**
     * The DER element at {@code at}, within {@code end}, of tag {@code tag}
     * (any with -1): where its content starts and ends. {@code what} names
     * the extension, to say it is malformed.
     */
    private static int[] element(byte[] der, int at, int end, int tag, String what) throws CertificateException {
        if (at + 2 > end || (tag >= 0 && (der[at] & 0xff) != tag) || (der[at] & 0x1f) == 0x1f) {
            throw new CertificateException("the certificate's " + what + " is malformed");
        }
        int length = der[at + 1] & 0xff;
        int start = at + 2;
        if (length >= 0x80) {
            int count = length & 0x7f;
            if (count == 0 || count > 3 || start + count > end) {
                throw new CertificateException("the certificate's " + what + " is malformed");
            }
            length = 0;
            for (int i = 0; i < count; i++) {
                length = (length << 8) | (der[start++] & 0xff);
            }
        }
        if (length > end - start) {
            throw new CertificateException("the certificate's " + what + " is malformed");
        }
        return new int[] {start, start + length};
    }

    /**
     * The address a name is, as Rust reads one: four decimal numbers without
     * leading zeros, or an IPv6 address kept as its sixteen bytes; null for
     * anything else. Only a literal is read: no name is looked up.
     */
    static byte[] address(String name) {
        byte[] four = ipv4(name);
        return four != null ? four : ipv6(name);
    }

    /** Four decimal numbers up to 255, without leading zeros: Rust's Ipv4Addr. */
    private static byte[] ipv4(String name) {
        if (!name.matches("(0|[1-9][0-9]{0,2})(\\.(0|[1-9][0-9]{0,2})){3}")) {
            return null;
        }
        byte[] bytes = new byte[4];
        String[] parts = name.split("\\.");
        for (int i = 0; i < 4; i++) {
            int part = Integer.parseInt(parts[i]);
            if (part > 255) {
                return null;
            }
            bytes[i] = (byte) part;
        }
        return bytes;
    }

    /**
     * Rust's Ipv6Addr, read here rather than by InetAddress, which looks a
     * name up when it is not a literal: eight groups of one to four hex
     * digits, or fewer around one "::" standing for at least one, the last
     * two of either side possibly an IPv4 address.
     */
    private static byte[] ipv6(String name) {
        int gap = name.indexOf("::");
        if (gap >= 0 && name.indexOf("::", gap + 1) >= 0) {
            return null;
        }
        List<Integer> head = groups(gap < 0 ? name : name.substring(0, gap), gap < 0);
        List<Integer> tail = gap < 0 ? List.of() : groups(name.substring(gap + 2), true);
        if (head == null || tail == null || (gap < 0 ? head.size() != 8 : head.size() + tail.size() > 7)) {
            return null;
        }
        byte[] bytes = new byte[16];
        for (int i = 0; i < head.size(); i++) {
            bytes[2 * i] = (byte) (head.get(i) >> 8);
            bytes[2 * i + 1] = (byte) (int) head.get(i);
        }
        for (int i = 0, at = 8 - tail.size(); i < tail.size(); i++, at++) {
            bytes[2 * at] = (byte) (tail.get(i) >> 8);
            bytes[2 * at + 1] = (byte) (int) tail.get(i);
        }
        return bytes;
    }

    /**
     * The 16-bit groups of one side of an IPv6 address, an IPv4 address at
     * its end (where last is set) counting as two; null where it is not one.
     */
    private static List<Integer> groups(String side, boolean last) {
        List<Integer> groups = new ArrayList<>();
        if (side.isEmpty()) {
            return groups;
        }
        String[] parts = side.split(":", -1);
        for (int i = 0; i < parts.length; i++) {
            if (last && i == parts.length - 1 && parts[i].contains(".")) {
                byte[] four = ipv4(parts[i]);
                if (four == null) {
                    return null;
                }
                groups.add(((four[0] & 0xff) << 8) | (four[1] & 0xff));
                groups.add(((four[2] & 0xff) << 8) | (four[3] & 0xff));
            } else if (parts[i].matches("[0-9A-Fa-f]{1,4}")) {
                groups.add(Integer.parseInt(parts[i], 16));
            } else {
                return null;
            }
        }
        return groups;
    }

    // within, dnsWithin, addressWithin, dnsMatches and validDnsId below are
    // ports of rustls-webpki's check_name_constraints and
    // check_presented_id_conforms_to_constraints (src/subject_name/mod.rs),
    // presented_id_matches_constraint (src/subject_name/ip_address.rs),
    // presented_id_matches_reference_id and is_valid_dns_id
    // (src/subject_name/dns_name.rs), under its license:
    //
    // Copyright 2015-2020 Brian Smith.
    // Copyright 2022 Rafael Fernández López.
    //
    // Permission to use, copy, modify, and/or distribute this software for any
    // purpose with or without fee is hereby granted, provided that the above
    // copyright notice and this permission notice appear in all copies.
    //
    // THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHORS DISCLAIM ALL WARRANTIES
    // WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
    // MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHORS BE LIABLE FOR
    // ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
    // WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
    // ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF
    // OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.

    // ------------------------------------------- the names an authority allows

    private static final int DIRECTORY_NAME = 0xa4;
    private static final int URI = 0x86;

    /**
     * Adds a certificate's nameConstraints, if it has them, to those over
     * the certificates below it: the content of their SEQUENCE, and whose
     * they are.
     */
    private static void constrains(X509Certificate certificate, List<Object[]> constraints) throws CertificateException {
        byte[] value = certificate.getExtensionValue(NAME_CONSTRAINTS);
        if (value == null) {
            return;
        }
        int[] octets = element(value, 0, value.length, 0x04, "nameConstraints");
        int[] sequence = element(value, octets[0], octets[1], 0x30, "nameConstraints");
        if (sequence[1] != octets[1]) {
            throw new CertificateException("the certificate's nameConstraints is malformed");
        }
        constraints.add(new Object[] {Arrays.copyOfRange(value, sequence[0], sequence[1]),
                certificate.getSubjectX500Principal().getName()});
    }

    /**
     * Whether a certificate's names are within an authority's
     * nameConstraints, as webpki decides (check_name_constraints, in
     * src/subject_name/mod.rs): each name of its subjectAltName, and its
     * subject as a directoryName. A name is held only to the subtrees of
     * its own form; webpki takes no constraint on a directoryName or a URI
     * as met, and refuses any of the forms it does not read.
     */
    static void within(X509Certificate certificate, byte[] constraints, String whose) throws CertificateException {
        int at = 0;
        int[] permitted = null;
        int[] excluded = null;
        if (at < constraints.length && (constraints[at] & 0xff) == 0xa0) {
            permitted = element(constraints, at, constraints.length, 0xa0, "nameConstraints");
            at = permitted[1];
        }
        if (at < constraints.length && (constraints[at] & 0xff) == 0xa1) {
            excluded = element(constraints, at, constraints.length, 0xa1, "nameConstraints");
            at = excluded[1];
        }
        if (at != constraints.length) {
            throw new CertificateException("the certificate's nameConstraints is malformed");
        }
        String subject = certificate.getSubjectX500Principal().getName();
        for (byte[][] name : subjectAltNames(certificate)) {
            int form = form(name[0][0] & 0xff, "subjectAltName");
            within(form, name[1], constraints, permitted, excluded, subject, whose);
        }
        within(DIRECTORY_NAME, null, constraints, permitted, excluded, subject, whose);
    }

    /** A GeneralName's tag, as webpki reads one: its own for the forms it knows, else that of no form. */
    private static int form(int tag, String what) throws CertificateException {
        return switch (tag) {
            case DNS_NAME, DIRECTORY_NAME, IP_ADDRESS, URI -> tag;
            // otherName, rfc822Name, x400Address, ediPartyName, registeredID
            case 0xa0, 0x81, 0xa3, 0xa5, 0x88 -> tag & 0x1f;
            default -> throw new CertificateException("the certificate's " + what + " is malformed");
        };
    }

    private static void within(int form, byte[] name, byte[] constraints, int[] permitted, int[] excluded, String subject,
            String whose) throws CertificateException {
        for (int[] subtrees : new int[][] {permitted, excluded}) {
            if (subtrees == null) {
                continue;
            }
            boolean allowing = subtrees == permitted;
            boolean matched = false;
            boolean missed = false;
            for (int at = subtrees[0]; at < subtrees[1];) {
                int[] subtree = element(constraints, at, subtrees[1], 0x30, "nameConstraints");
                at = subtree[1];
                // A subtree is its base alone: webpki takes no minimum or maximum.
                int[] base = element(constraints, subtree[0], subtree[1], -1, "nameConstraints");
                if (base[1] != subtree[1]) {
                    throw new CertificateException("the certificate's nameConstraints is malformed");
                }
                int baseForm = form(constraints[subtree[0]] & 0xff, "nameConstraints");
                if (baseForm != form) {
                    continue;
                }
                byte[] value = Arrays.copyOfRange(constraints, base[0], base[1]);
                boolean matches = switch (form) {
                    case DNS_NAME -> dnsWithin(name, value, allowing);
                    case IP_ADDRESS -> addressWithin(name, value);
                    // Not read: no name of this form is allowed, every one excluded.
                    case DIRECTORY_NAME, URI -> !allowing;
                    default -> throw new CertificateException("the certificate " + subject
                            + " has a name of a form whose nameConstraints are not read, constrained by " + whose);
                };
                if (allowing) {
                    matched |= matches;
                    missed |= !matches;
                } else if (matches) {
                    throw outside(subject, whose);
                }
            }
            if (missed && !matched) {
                throw outside(subject, whose);
            }
        }
    }

    private static CertificateException outside(String subject, String whose) {
        return new CertificateException("the certificate " + subject + " in the server's chain has a name outside the nameConstraints of "
                + whose);
    }

    /**
     * webpki's presented_id_matches_reference_id for a name constraint
     * (src/subject_name/dns_name.rs): whether a presented DNS name is within
     * a dNSName subtree. For an allowed subtree a wildcard is read as
     * written, standing for no name: {@code *.www.example.com} is within
     * {@code www.example.com}, since every name it stands for is, and
     * {@code *.example.com} is not. For an excluded subtree it is within
     * where any name it stands for would be.
     */
    static boolean dnsWithin(byte[] presented, byte[] constraint, boolean allowing) throws CertificateException {
        if (!validDnsId(presented, IdRole.PRESENTED, true)) {
            throw new CertificateException("the certificate has a malformed DNS name");
        }
        if (!validDnsId(constraint, IdRole.CONSTRAINT, false)) {
            throw new CertificateException("the certificate's nameConstraints is malformed");
        }
        int p = 0;
        int r = 0;
        if (presented.length > constraint.length) {
            if (constraint.length == 0) {
                // An empty constraint is every name.
                return true;
            }
            if (constraint[0] == '.') {
                p = presented.length - constraint.length;
            } else {
                p = presented.length - constraint.length - 1;
                if (presented[p++] != '.') {
                    return false;
                }
            }
        }
        if (p < presented.length && presented[p] == '*' && !allowing) {
            p++;
            while (true) {
                if (r >= constraint.length) {
                    return false;
                }
                r++;
                if (r < constraint.length && constraint[r] == '.') {
                    break;
                }
            }
        }
        while (true) {
            if (p >= presented.length || r >= constraint.length) {
                return false;
            }
            byte pb = presented[p++];
            byte rb = constraint[r++];
            if (lower(pb) != lower(rb)) {
                return false;
            }
            if (p == presented.length) {
                if (pb == '.') {
                    throw new CertificateException("the certificate has a malformed DNS name");
                }
                break;
            }
        }
        return r == constraint.length;
    }

    /**
     * webpki's presented_id_matches_constraint (src/subject_name/ip_address.rs):
     * whether an address is within an iPAddress subtree, an address and its
     * mask. An address of one family is never within a subtree of the other.
     */
    static boolean addressWithin(byte[] address, byte[] constraint) throws CertificateException {
        if (address.length != 4 && address.length != 16) {
            throw new CertificateException("the certificate has a malformed address");
        }
        if (address.length * 2 != constraint.length) {
            if (constraint.length == 8 || constraint.length == 32) {
                return false;
            }
            throw new CertificateException("the certificate's nameConstraints is malformed");
        }
        boolean zero = false;
        for (int i = 0; i < address.length; i++) {
            int mask = constraint[address.length + i] & 0xff;
            // A mask is ones and then zeros.
            int ones = 0;
            while (ones < 8 && (mask & (0x80 >> ones)) != 0) {
                ones++;
            }
            int zeros = 0;
            while (zeros < 8 && (mask & (1 << zeros)) == 0) {
                zeros++;
            }
            if (ones + zeros != 8 || (zero && mask != 0)) {
                throw new CertificateException("the certificate's nameConstraints is malformed");
            }
            zero |= mask != 0xff;
            if (((address[i] ^ constraint[i]) & mask) != 0) {
                return false;
            }
        }
        return true;
    }

    /** webpki's presented_id_matches_reference_id, for a name the client connects by. */
    static boolean dnsMatches(byte[] presented, byte[] reference) {
        if (!validDnsId(presented, IdRole.PRESENTED, true) || !validDnsId(reference, IdRole.REFERENCE, false)) {
            return false;
        }
        int p = 0;
        int r = 0;
        if (presented[0] == '*') {
            // The wildcard stands for the reference's whole first label, of
            // one byte or more.
            p = 1;
            while (true) {
                if (r >= reference.length) {
                    return false;
                }
                r++;
                if (r < reference.length && reference[r] == '.') {
                    break;
                }
            }
        }
        while (true) {
            if (p >= presented.length || r >= reference.length) {
                return false;
            }
            byte pb = presented[p++];
            byte rb = reference[r++];
            if (lower(pb) != lower(rb)) {
                return false;
            }
            if (p == presented.length) {
                if (pb == '.') {
                    return false;
                }
                break;
            }
        }
        // A presented name matches the same name made absolute.
        if (r < reference.length) {
            if (reference[r++] != '.') {
                return false;
            }
            return r == reference.length;
        }
        return true;
    }

    private static int lower(byte b) {
        return b >= 'A' && b <= 'Z' ? b + ('a' - 'A') : b;
    }

    /** What a DNS name is to webpki: one the client connects by, one a certificate presents, or a name constraint. */
    enum IdRole {
        REFERENCE,
        PRESENTED,
        CONSTRAINT
    }

    /**
     * webpki's is_valid_dns_id: a presented name may have a wildcard, a
     * reference may be absolute, and a constraint may be empty or start
     * with a dot.
     */
    static boolean validDnsId(byte[] name, IdRole role, boolean allowWildcard) {
        if (name.length > 253) {
            return false;
        }
        if (role == IdRole.CONSTRAINT && name.length == 0) {
            return true;
        }
        int at = 0;
        int dots = 0;
        int labelLength = 0;
        boolean allNumeric = false;
        boolean endsWithHyphen = false;
        boolean wildcard = allowWildcard && name.length > 0 && name[0] == '*';
        boolean first = !wildcard;
        if (wildcard) {
            if (name.length < 2 || name[1] != '.') {
                return false;
            }
            at = 2;
            dots++;
        }
        while (true) {
            if (at >= name.length) {
                return false;
            }
            byte b = name[at++];
            if (b == '-') {
                if (labelLength == 0) {
                    return false;
                }
                allNumeric = false;
                endsWithHyphen = true;
                if (++labelLength > 63) {
                    return false;
                }
            } else if (b >= '0' && b <= '9') {
                if (labelLength == 0) {
                    allNumeric = true;
                }
                endsWithHyphen = false;
                if (++labelLength > 63) {
                    return false;
                }
            } else if ((b >= 'a' && b <= 'z') || (b >= 'A' && b <= 'Z') || b == '_') {
                allNumeric = false;
                endsWithHyphen = false;
                if (++labelLength > 63) {
                    return false;
                }
            } else if (b == '.') {
                dots++;
                if ((labelLength == 0 && (role != IdRole.CONSTRAINT || !first)) || endsWithHyphen) {
                    return false;
                }
                labelLength = 0;
            } else {
                return false;
            }
            first = false;
            if (at >= name.length) {
                break;
            }
        }
        if (labelLength == 0 && role != IdRole.REFERENCE) {
            return false;
        }
        if (endsWithHyphen || allNumeric) {
            return false;
        }
        if (wildcard && (labelLength == 0 ? dots : dots + 1) < 3) {
            return false;
        }
        return true;
    }
}
