package io.github.hoiekim.database.client;

import java.net.Inet4Address;
import java.net.InetAddress;
import java.net.Socket;
import java.net.UnknownHostException;
import java.nio.charset.StandardCharsets;
import java.security.GeneralSecurityException;
import java.security.KeyStore;
import java.security.cert.CertificateException;
import java.security.cert.X509Certificate;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import javax.net.ssl.SSLEngine;
import javax.net.ssl.SSLSession;
import javax.net.ssl.SSLSocket;
import javax.net.ssl.TrustManager;
import javax.net.ssl.TrustManagerFactory;
import javax.net.ssl.X509ExtendedTrustManager;

/**
 * Verifies the server's certificate against authorities, as the Rust client
 * does: an authority vouches for it, and it is for the name the client
 * connects by. The JVM's PKIX check says whether an authority vouches; what
 * the certificate is for is then read here, from its subjectAltName alone,
 * as the Rust client reads it, and not as Java's "HTTPS" check does (which
 * also takes the common name and a wildcard inside a label).
 *
 * <p>The authorities of a file are taken only as issuers of the server's
 * certificate: the server's own certificate in the file is not taken for
 * itself, unless it is its own issuer.
 */
final class Verifier extends X509ExtendedTrustManager {
    private final X509ExtendedTrustManager all;
    /** The file's certificates, or none for the JVM's authorities. */
    private final List<X509Certificate> file;
    private final String path;

    /** Against the JVM's authorities. */
    static Verifier system() throws GeneralSecurityException, java.io.IOException {
        return new Verifier(pkix(null), List.of(), null);
    }

    /** Against the certificates of a file, at least one. */
    static Verifier authorities(String path, List<X509Certificate> file) throws GeneralSecurityException, java.io.IOException {
        return new Verifier(pkix(file), List.copyOf(file), path);
    }

    private Verifier(X509ExtendedTrustManager all, List<X509Certificate> file, String path) {
        this.all = all;
        this.file = file;
        this.path = path;
    }

    /** The JVM's PKIX check over these authorities, or over the JVM's own with null. */
    private static X509ExtendedTrustManager pkix(List<X509Certificate> authorities) throws GeneralSecurityException, java.io.IOException {
        TrustManagerFactory factory = TrustManagerFactory.getInstance("PKIX");
        if (authorities == null) {
            factory.init((KeyStore) null);
        } else {
            KeyStore store = KeyStore.getInstance(KeyStore.getDefaultType());
            store.load(null, null);
            int i = 0;
            for (X509Certificate authority : authorities) {
                store.setCertificateEntry("authority-" + i++, authority);
            }
            factory.init(store);
        }
        for (TrustManager manager : factory.getTrustManagers()) {
            if (manager instanceof X509ExtendedTrustManager extended) {
                return extended;
            }
        }
        throw new GeneralSecurityException("this Java has no PKIX trust manager");
    }

    /**
     * The check that takes the file's certificates only as issuers: where
     * the server's certificate is itself in the file, the others. The JVM
     * would take a certificate it trusts for itself.
     */
    X509ExtendedTrustManager over(X509Certificate[] chain) throws CertificateException {
        if (chain == null || chain.length == 0) {
            throw new CertificateException("the server presented no certificate");
        }
        X509Certificate server = chain[0];
        if (file.isEmpty() || selfIssued(server)) {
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
        } catch (GeneralSecurityException | java.io.IOException e) {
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

    private static final String SERVER_AUTH = "1.3.6.1.5.5.7.3.1";

    /**
     * What webpki asks of the server's own certificate whatever vouched for
     * it: that it is in its dates, and that an extendedKeyUsage, where it
     * has one, names serverAuth. The JVM's PKIX check asks neither of a
     * certificate it trusts for itself (a self-signed one in tls_ca), and
     * takes anyExtendedKeyUsage for serverAuth, which webpki does not.
     */
    static void endEntity(X509Certificate server) throws CertificateException {
        server.checkValidity();
        List<String> usages = server.getExtendedKeyUsage();
        if (usages != null && !usages.contains(SERVER_AUTH)) {
            throw new CertificateException("the server's certificate is not for a TLS server: its extendedKeyUsage is "
                    + String.join(", ", usages) + ", without serverAuth (" + SERVER_AUTH + ")");
        }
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
        byte[] address = validDnsId(reference, false, false) ? null : address(name);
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
        int[] octets = element(value, 0, value.length, 0x04);
        int[] names = element(value, octets[0], octets[1], 0x30);
        if (octets[1] != names[1]) {
            throw new CertificateException("the certificate's subjectAltName is malformed");
        }
        int at = names[0];
        while (at < names[1]) {
            int[] entry = element(value, at, names[1], -1);
            entries.add(new byte[][] {{value[at]}, Arrays.copyOfRange(value, entry[0], entry[1])});
            at = entry[1];
        }
        return entries;
    }

    /**
     * The DER element at {@code at}, within {@code end}, of tag {@code tag}
     * (any with -1): where its content starts and ends.
     */
    private static int[] element(byte[] der, int at, int end, int tag) throws CertificateException {
        if (at + 2 > end || (tag >= 0 && (der[at] & 0xff) != tag) || (der[at] & 0x1f) == 0x1f) {
            throw new CertificateException("the certificate's subjectAltName is malformed");
        }
        int length = der[at + 1] & 0xff;
        int start = at + 2;
        if (length >= 0x80) {
            int count = length & 0x7f;
            if (count == 0 || count > 3 || start + count > end) {
                throw new CertificateException("the certificate's subjectAltName is malformed");
            }
            length = 0;
            for (int i = 0; i < count; i++) {
                length = (length << 8) | (der[start++] & 0xff);
            }
        }
        if (length > end - start) {
            throw new CertificateException("the certificate's subjectAltName is malformed");
        }
        return new int[] {start, start + length};
    }

    /**
     * The address a name is, as Rust reads one: four decimal numbers without
     * leading zeros, or an IPv6 address kept as its sixteen bytes; null for
     * anything else. Only a literal is read: no name is looked up.
     */
    static byte[] address(String name) {
        if (name.matches("(0|[1-9][0-9]{0,2})(\\.(0|[1-9][0-9]{0,2})){3}")) {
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
        if (!name.contains(":") || !name.matches("[0-9A-Fa-f:.]+")) {
            return null;
        }
        try {
            InetAddress parsed = InetAddress.getByName(name);
            byte[] bytes = parsed.getAddress();
            if (parsed instanceof Inet4Address) {
                // Java reads ::ffff:a.b.c.d as an IPv4 address; Rust keeps
                // it an IPv6 one.
                byte[] mapped = new byte[16];
                mapped[10] = (byte) 0xff;
                mapped[11] = (byte) 0xff;
                System.arraycopy(bytes, 0, mapped, 12, 4);
                return mapped;
            }
            return bytes;
        } catch (UnknownHostException e) {
            return null;
        }
    }

    // dnsMatches and validDnsId below are ports of rustls-webpki's
    // presented_id_matches_reference_id and is_valid_dns_id
    // (src/subject_name/dns_name.rs), under its license:
    //
    // Copyright 2015-2020 Brian Smith.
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

    /** webpki's presented_id_matches_reference_id, for a name the client connects by. */
    static boolean dnsMatches(byte[] presented, byte[] reference) {
        if (!validDnsId(presented, true, true) || !validDnsId(reference, false, false)) {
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

    /** webpki's is_valid_dns_id: a presented name may have a wildcard, a reference may be absolute. */
    static boolean validDnsId(byte[] name, boolean presented, boolean allowWildcard) {
        if (name.length > 253) {
            return false;
        }
        int at = 0;
        int dots = 0;
        int labelLength = 0;
        boolean allNumeric = false;
        boolean endsWithHyphen = false;
        boolean wildcard = allowWildcard && name.length > 0 && name[0] == '*';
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
                if (labelLength == 0 || endsWithHyphen) {
                    return false;
                }
                labelLength = 0;
            } else {
                return false;
            }
            if (at >= name.length) {
                break;
            }
        }
        if (labelLength == 0 && presented) {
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
