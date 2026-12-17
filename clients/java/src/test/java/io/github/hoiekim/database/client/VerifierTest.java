package io.github.hoiekim.database.client;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.ByteArrayInputStream;
import java.nio.charset.StandardCharsets;
import java.security.cert.CertificateException;
import java.security.cert.CertificateFactory;
import java.security.cert.X509Certificate;
import java.util.HexFormat;
import java.util.List;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.function.Executable;

/** What a certificate is taken for, as webpki (the Rust client's verifier) takes it. */
class VerifierTest {
    static boolean matches(String presented, String reference) {
        return Verifier.dnsMatches(presented.getBytes(StandardCharsets.US_ASCII), reference.getBytes(StandardCharsets.US_ASCII));
    }

    static X509Certificate fixture(String name) throws Exception {
        byte[] der = Tls.read(TestServer.fixture(name)).get(0);
        return (X509Certificate) CertificateFactory.getInstance("X.509").generateCertificate(new ByteArrayInputStream(der));
    }

    // Cases of webpki's own table (subject_name/dns_name.rs).
    @Test
    void aDnsNameMatchesAsWebpkiMatchesIt() {
        assertTrue(matches("example.com", "example.com"));
        assertTrue(matches("example.com", "EXAMPLE.COM"));
        assertTrue(matches("EXAMPLE.com", "example.COM"));
        assertFalse(matches("example.com", "example.org"));
        assertFalse(matches("example.com", "www.example.com"));
        // A presented name matches the same name made absolute, never the other way round.
        assertTrue(matches("example.com", "example.com."));
        assertFalse(matches("example.com.", "example.com"));
        assertFalse(matches("example.com.", "example.com."));
        // A wildcard is a whole leftmost label, for exactly one label.
        assertTrue(matches("*.example.com", "foo.example.com"));
        assertTrue(matches("*.example.com", "FOO.EXAMPLE.COM"));
        assertFalse(matches("*.example.com", "example.com"));
        assertFalse(matches("*.example.com", "bar.foo.example.com"));
        assertFalse(matches("*.example.com", ".example.com"));
        // Never inside a label, and never with fewer than two labels after it.
        assertFalse(matches("d*.example.test", "db.example.test"));
        assertFalse(matches("d*.example.test", "d.example.test"));
        assertFalse(matches("*b.example.test", "db.example.test"));
        assertFalse(matches("f*o.example.com", "foo.example.com"));
        assertFalse(matches("*.com", "example.com"));
        assertFalse(matches("*.*.example.com", "a.b.example.com"));
        assertFalse(matches("foo.*.example.com", "foo.bar.example.com"));
        // Names that are no DNS names.
        assertFalse(matches("", "a"));
        assertFalse(matches("a", ""));
        assertFalse(matches("1.2.3.4", "1.2.3.4"));
        assertFalse(matches("-a.example.com", "-a.example.com"));
        assertFalse(matches("a-.example.com", "a-.example.com"));
        assertFalse(matches("a..example.com", "a..example.com"));
        assertTrue(matches("a_b.example.com", "a_b.example.com"));
        assertFalse(matches("a" + "b".repeat(63) + ".com", "a" + "b".repeat(63) + ".com"));
    }

    @Test
    void anAddressIsReadAsRustReadsOne() {
        assertArrayEquals(new byte[] {127, 0, 0, 1}, Verifier.address("127.0.0.1"));
        assertNull(Verifier.address("127.0.0.01"));
        assertNull(Verifier.address("256.0.0.1"));
        assertNull(Verifier.address("1.2.3"));
        assertNull(Verifier.address("localhost"));
        assertNull(Verifier.address("[::1]"));
        assertNull(Verifier.address("fe80::1%eth0"));
        byte[] loopback = new byte[16];
        loopback[15] = 1;
        assertArrayEquals(loopback, Verifier.address("::1"));
        // An IPv4 address within IPv6 stays an IPv6 one, as in Rust.
        byte[] mapped = new byte[16];
        mapped[10] = (byte) 0xff;
        mapped[11] = (byte) 0xff;
        mapped[12] = 127;
        mapped[15] = 1;
        assertArrayEquals(mapped, Verifier.address("::ffff:127.0.0.1"));
        assertArrayEquals(mapped, Verifier.address("0:0:0:0:0:FFFF:127.0.0.1"));
        byte[] full = new byte[16];
        for (int i = 0; i < 16; i += 2) {
            full[i + 1] = (byte) (i / 2 + 1);
        }
        assertArrayEquals(full, Verifier.address("1:2:3:4:5:6:7:8"));
        assertArrayEquals(full, Verifier.address("0001:2:3:4:5:6:7:8"));
        assertArrayEquals(new byte[16], Verifier.address("::"));
        byte[] first = new byte[16];
        first[1] = 1;
        assertArrayEquals(first, Verifier.address("1::"));
        // Strings of the same letters that are no address are refused, and
        // never looked up as a name.
        for (String name : List.of("1:2", ":::", "1:::2", "1::2::3", ":1::", "1::2:", "1:2:3:4:5:6:7:8:9",
                "1:2:3:4:5:6:7::8", "1:2:3:4:5:6:7:8::", "00001::", "::1.2.3", "::1.2.3.04", "1.2.3.4::",
                "::1.2.3.4:5", "1:2:3:4:5:6:7:1.2.3.4", "::g", "...:", "")) {
            assertNull(Verifier.address(name), name);
        }
    }

    @Test
    void aCertificateIsForItsSubjectAltNamesAlone() throws Exception {
        X509Certificate server = fixture("server.pem");
        for (String name : List.of("localhost", "database.test", "DATABASE.test", "database.test.", "127.0.0.1", "::1",
                "0:0:0:0:0:0:0:1")) {
            assertTrue(Verifier.isFor(server, name), name);
        }
        for (String name : List.of("server", "elsewhere.test", "127.0.0.2", "::ffff:127.0.0.1", "test", "")) {
            assertFalse(Verifier.isFor(server, name), name);
        }
        // Its common name is no name it is for.
        assertFalse(Verifier.isFor(fixture("common-name.pem"), "database.test"));
        X509Certificate partial = fixture("partial-wildcard.pem");
        for (String name : List.of("db.example.test", "d.example.test", "d*.example.test")) {
            assertFalse(Verifier.isFor(partial, name), name);
        }
    }

    // A file's certificate is taken only as the issuer of the server's: the
    // server's own is passed over, unless it is its own issuer.
    @Test
    void theServersOwnCertificateInTheFileIsNotTakenForItself() throws Exception {
        X509Certificate server = fixture("server.pem");
        X509Certificate authority = fixture("ca.pem");
        Verifier alone = Verifier.authorities("server.pem", List.of(server));
        CertificateException refused = assertThrows(CertificateException.class, () -> alone.over(new X509Certificate[] {server}));
        assertTrue(refused.getMessage().contains("taken only as the issuer"), refused::getMessage);
        // Beside its issuer, the issuer is checked, without it.
        Verifier both = Verifier.authorities("both.pem", List.of(server, authority));
        assertFalse(both.over(new X509Certificate[] {server}) == both.over(new X509Certificate[] {fixture("stranger.pem")}));
        // A certificate that is its own issuer is taken for itself.
        Verifier self = Verifier.authorities("ca.pem", List.of(authority));
        assertSame(self.over(new X509Certificate[] {fixture("stranger.pem")}), self.over(new X509Certificate[] {authority}));
    }

    // Its own issuer is a certificate named so and signed by its own key:
    // one named so but signed by another is not taken for itself.
    @Test
    void aCertificateNamedItsOwnIssuerIsItsOwnIssuerOnlyIfItsKeySignedIt() throws Exception {
        try (Pki pki = new Pki()) {
            Pki.Cert signer = pki.root("/CN=Self");
            X509Certificate named = pki.server("/CN=Self", signer).certificate();
            assertEquals(named.getSubjectX500Principal(), named.getIssuerX500Principal());
            Verifier alone = Verifier.authorities("named.pem", List.of(named));
            CertificateException refused = assertThrows(CertificateException.class, () -> alone.over(new X509Certificate[] {named}));
            assertTrue(refused.getMessage().contains("taken only as the issuer"), refused::getMessage);
            X509Certificate self = pki.server("/CN=Self", null).certificate();
            Verifier itself = Verifier.authorities("self.pem", List.of(self));
            assertSame(itself.over(new X509Certificate[] {self}), itself.over(new X509Certificate[] {named}));
        }
    }

    static boolean within(String presented, String constraint, boolean allowing) throws CertificateException {
        return Verifier.dnsWithin(presented.getBytes(StandardCharsets.US_ASCII), constraint.getBytes(StandardCharsets.US_ASCII), allowing);
    }

    // Cases of webpki's own reasoning (subject_name/dns_name.rs) for a
    // dNSName constraint.
    @Test
    void aDnsNameIsWithinAConstraintAsWebpkiDecides() throws Exception {
        for (boolean allowing : List.of(true, false)) {
            assertTrue(within("www.example.com", "example.com", allowing));
            assertTrue(within("example.com", "example.com", allowing));
            assertTrue(within("EXAMPLE.com", "example.COM", allowing));
            assertFalse(within("badexample.com", "example.com", allowing));
            assertTrue(within("www.example.com", ".example.com", allowing));
            assertFalse(within("example.com", ".example.com", allowing));
            assertFalse(within("badexample.com", ".example.com", allowing));
            // The empty constraint is every name.
            assertTrue(within("example.com", "", allowing));
            assertFalse(within("example.org", "example.com", allowing));
            assertThrows(CertificateException.class, () -> within("example.com", "example.com.", allowing));
            assertThrows(CertificateException.class, () -> within("example..com", "example.com", allowing));
        }
        // A wildcard is within an allowed subtree only where its every name is,
        // and within an excluded one where any of its names is.
        assertTrue(within("*.example.com", "example.com", true));
        assertFalse(within("*.example.com", "evil.example.com", true));
        assertTrue(within("*.example.com", "evil.example.com", false));
    }

    @Test
    void anAddressIsWithinAConstraintAsWebpkiDecides() throws Exception {
        byte[] net = {(byte) 192, 0, 2, 0, (byte) 255, (byte) 255, (byte) 255, 0};
        assertTrue(Verifier.addressWithin(new byte[] {(byte) 192, 0, 2, 1}, net));
        assertFalse(Verifier.addressWithin(new byte[] {(byte) 192, 0, 3, 1}, net));
        // An address of one family is never within a subtree of the other.
        assertFalse(Verifier.addressWithin(new byte[16], net));
        assertFalse(Verifier.addressWithin(new byte[] {(byte) 192, 0, 2, 1}, new byte[32]));
        // A mask is ones and then zeros.
        assertThrows(CertificateException.class,
                () -> Verifier.addressWithin(new byte[4], new byte[] {0, 0, 0, 0, (byte) 255, 0, (byte) 255, 0}));
        assertThrows(CertificateException.class,
                () -> Verifier.addressWithin(new byte[4], new byte[] {0, 0, 0, 0, (byte) 0xf0, 0x0f, 0, 0}));
        assertThrows(CertificateException.class, () -> Verifier.addressWithin(new byte[4], new byte[6]));
        assertTrue(Verifier.addressWithin(new byte[4], new byte[8]));
    }

    // webpki refuses a chain in which any certificate, the trusted authority
    // included, has a key it distrusts (eMudhra's G3 authorities: this is
    // rustls-webpki 0.103.17's data/distrusted/EMDVTLSCAG3B.spki.der).
    // Nobody holds one, so a certificate is given one without signing it.
    @Test
    void aDistrustedKeyIsRefusedWhereverItStands() throws Exception {
        String distrusted = "3076301006072a8648ce3d020106052b8104002203620004e79ed9c04a9773c4735e51111da85ac2bd5e64ab374b80e12cbc20"
                + "38ec1e4f0e3b812fc9859e1e67afb04e2f8bc97f7485ba65aa911ee8a4e45b62d5cc03d56be678b3c38cb4dc937ca2460e238453c892935d29d"
                + "44f91e15606b63ccedab468";
        X509Certificate own = fixture("server.pem");
        X509Certificate given = (X509Certificate) CertificateFactory.getInstance("X.509")
                .generateCertificate(new ByteArrayInputStream(Pki.withKey(own.getEncoded(), HexFormat.of().parseHex(distrusted))));
        assertEquals("EC", given.getPublicKey().getAlgorithm());
        // The server's certificate and every one below the authority are asked; the authority's key is asked.
        for (Executable check : List.<Executable>of(() -> Verifier.asked(given, "it"), () -> Verifier.key(given, "it"))) {
            CertificateException refused = assertThrows(CertificateException.class, check);
            assertEquals("it has a key the Rust client distrusts (one of eMudhra's G3 authorities)", refused.getMessage());
        }
        // The certificate as it was is taken.
        Verifier.asked(own, "it");
        Verifier.key(own, "it");
    }

    // A name no certificate can be for is quoted in the message as Rust's
    // {:?} quotes it (rustc writes these exact strings).
    @Test
    void aNameIsQuotedAsRustQuotesIt() {
        assertEquals("\"no name\\n\"", Client.quoted("no name\n"));
        assertEquals("\"a\\u{a0}b\\u{3000}c\\u{301}d\\u{20dd}e f\\u{2028}\"",
                Client.quoted("a\u00a0b\u3000c\u0301d\u20dde f\u2028"));
        assertEquals("\"\\\"\\\\\\0\\t\\u{7f}\\u{200b}é\"", Client.quoted("\"\\\0\t\u007f\u200b\u00e9"));
    }
}
