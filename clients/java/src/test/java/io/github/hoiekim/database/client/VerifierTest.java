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
import java.util.List;
import org.junit.jupiter.api.Test;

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
        assertEquals(16, Verifier.address("::ffff:127.0.0.1").length);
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
}
