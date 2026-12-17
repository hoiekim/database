// R-O12, rule 17(d): the rules webpki verifies a server's certificate by,
// which the Rust client follows, each tried by a handshake with a server
// that serves certificates made here for it, and a tls_ca file of
// authorities made here too.

using System;
using System.Collections.Generic;
using System.Formats.Asn1;
using System.IO;
using System.Linq;
using System.Net;
using System.Security.Cryptography;
using System.Security.Cryptography.X509Certificates;
using System.Threading;
using System.Threading.Tasks;
using Xunit;
using DbClient = Hoie.Database.Client.Client;

namespace Hoie.Database.Client.Tests;

[Collection("server")]
public sealed class WebpkiRulesTests
{
    private const string ServerAuth = "1.3.6.1.5.5.7.3.1";
    private const string ClientAuth = "1.3.6.1.5.5.7.3.2";
    private const string AnyUsage = "2.5.29.37.0";
    private const string Name = "localhost";

    private static readonly DateTimeOffset Now = DateTimeOffset.UtcNow;
    private static int s_serial;

    public WebpkiRulesTests() => ServerFixture.NeedServer();

    /// <summary>A certificate made here, with its key.</summary>
    private sealed class Made(X509Certificate2 certificate, ECDsa key)
    {
        public X509Certificate2 Certificate { get; } = certificate;

        public ECDsa Key { get; } = key;

        public string Pem => Certificate.ExportCertificatePem() + "\n";
    }

    /// <summary>What a certificate made here is like, besides what it is for.</summary>
    private sealed record Shape
    {
        /// <summary>An authority, or else a server's certificate for localhost and 127.0.0.1.</summary>
        public bool Authority { get; init; }

        /// <summary>Its extendedKeyUsage: none at all if null, and an empty one if empty. A server's lists serverAuth unless told otherwise.</summary>
        public string[]? Usages { get; init; }

        /// <summary>Its nameConstraints, encoded, if any.</summary>
        public byte[]? Constraints { get; init; }

        /// <summary>Whether it names its key and its issuer's.</summary>
        public bool KeyIds { get; init; } = true;

        public DateTimeOffset? Until { get; init; }
    }

    private static readonly Shape Leaf = new() { Usages = [ServerAuth] };
    private static readonly Shape Authority = new() { Authority = true };

    /// <summary>
    /// A certificate with <paramref name="shape"/>, issued by
    /// <paramref name="issuer"/>, or by itself if there is none.
    /// </summary>
    private static Made Make(string subject, Shape shape, Made? issuer) => Make(subject, shape, issuer?.Certificate.SubjectName, issuer?.Key, issuer?.Certificate);

    private static Made Make(string subject, Shape shape, X500DistinguishedName? issuerName, ECDsa? signer, X509Certificate2? issuer, Func<ECDsa, X509Extension>? authorityKeyId = null)
    {
        var key = ECDsa.Create(ECCurve.NamedCurves.nistP256);
        var request = new CertificateRequest(subject, key, HashAlgorithmName.SHA256);
        request.CertificateExtensions.Add(new X509BasicConstraintsExtension(shape.Authority, false, 0, true));
        request.CertificateExtensions.Add(new X509KeyUsageExtension(shape.Authority ? X509KeyUsageFlags.KeyCertSign : X509KeyUsageFlags.DigitalSignature, true));
        if (!shape.Authority)
        {
            var names = new SubjectAlternativeNameBuilder();
            names.AddDnsName(Name);
            names.AddIpAddress(IPAddress.Loopback);
            request.CertificateExtensions.Add(names.Build());
        }
        if (shape.Usages is string[] usages)
        {
            var oids = new OidCollection();
            foreach (string usage in usages)
            {
                oids.Add(new Oid(usage));
            }
            request.CertificateExtensions.Add(new X509EnhancedKeyUsageExtension(oids, false));
        }
        if (shape.Constraints is byte[] constraints)
        {
            request.CertificateExtensions.Add(new X509Extension("2.5.29.30", constraints, true));
        }
        if (shape.KeyIds)
        {
            request.CertificateExtensions.Add(new X509SubjectKeyIdentifierExtension(request.PublicKey, false));
            if (authorityKeyId is not null)
            {
                request.CertificateExtensions.Add(authorityKeyId(key));
            }
            else if (issuer is not null)
            {
                request.CertificateExtensions.Add(X509AuthorityKeyIdentifierExtension.CreateFromCertificate(issuer, includeKeyIdentifier: true, includeIssuerAndSerial: false));
            }
        }
        DateTimeOffset from = Now.AddDays(-2), until = shape.Until ?? Now.AddDays(30);
        byte[] serial = BitConverter.GetBytes(Interlocked.Increment(ref s_serial) + 0x1000);
        X509Certificate2 made = signer is null
            ? request.Create(new X500DistinguishedName(subject), X509SignatureGenerator.CreateForECDsa(key), from, until, serial)
            : request.Create(issuerName!, X509SignatureGenerator.CreateForECDsa(signer), from, until, serial);
        return new Made(made, key);
    }

    /// <summary>nameConstraints that permit these DNS names and addresses (each with its mask) alone.</summary>
    private static byte[] Permitted(string[] names, byte[][] addresses)
    {
        var writer = new AsnWriter(AsnEncodingRules.DER);
        using (writer.PushSequence())
        using (writer.PushSequence(new Asn1Tag(TagClass.ContextSpecific, 0)))
        {
            foreach (string name in names)
            {
                using (writer.PushSequence())
                {
                    writer.WriteCharacterString(UniversalTagNumber.IA5String, name, new Asn1Tag(TagClass.ContextSpecific, 2));
                }
            }
            foreach (byte[] address in addresses)
            {
                using (writer.PushSequence())
                {
                    writer.WriteOctetString(address, new Asn1Tag(TagClass.ContextSpecific, 7));
                }
            }
        }
        return writer.Encode();
    }

    /// <summary>A server serving <paramref name="served"/>, the first its own, and what a client trusting each file of authorities makes of it.</summary>
    private static async Task CheckAsync(Made[] served, Made[][] accepted, Made[][] refused)
    {
        string path = ServerFixture.NeedServer();
        string dir = Directory.CreateTempSubdirectory("database-csharp-webpki-").FullName;
        try
        {
            string chain = Path.Combine(dir, "chain.pem"), key = Path.Combine(dir, "chain.key");
            await File.WriteAllTextAsync(chain, string.Concat(served.Select(made => made.Pem)));
            await File.WriteAllTextAsync(key, served[0].Key.ExportPkcs8PrivateKeyPem() + "\n");
            Server server = await Server.StartAsync(
                path,
                _ => new Dictionary<string, string> { ["DATABASE_TLS_CERT"] = chain, ["DATABASE_TLS_KEY"] = key },
                TlsMode.Required);
            try
            {
                int files = 0;
                async Task<Tls> FileOf(Made[] authorities)
                {
                    string file = Path.Combine(dir, $"ca-{files++}.pem");
                    await File.WriteAllTextAsync(file, string.Concat(authorities.Select(made => made.Pem)));
                    return new Tls(file, Name);
                }
                foreach (Made[] authorities in accepted)
                {
                    await using DbClient db = await DbClient.ConnectAsync(server.Config(tls: await FileOf(authorities)));
                    await db.PingAsync();
                }
                foreach (Made[] authorities in refused)
                {
                    Tls tls = await FileOf(authorities);
                    var e = await Check.CodeAsync(ErrorCode.Connection, () => DbClient.ConnectAsync(server.Config(tls: tls)));
                    Assert.StartsWith($"the TLS handshake with the database at 127.0.0.1:{server.Port} failed: ", e.Message);
                }
            }
            finally
            {
                await server.StopAsync();
            }
        }
        finally
        {
            Directory.Delete(dir, recursive: true);
        }
    }

    // 1. The server's own certificate, issued by another, is no authority
    // alone in tls_ca; beside its issuer, the issuer is one.
    [Fact]
    public async Task TheServersOwnCertificateAloneIsNoAuthority()
    {
        Made root = Make("CN=root", Authority, null);
        Made leaf = Make("CN=leaf", Leaf, root);
        await CheckAsync([leaf], accepted: [[root], [leaf, root]], refused: [[leaf]]);
    }

    [Fact]
    public async Task TheServersOwnCertificateAloneIsNoAuthorityWhereItsIntermediateIsSentAfterIt()
    {
        Made root = Make("CN=root", Authority, null);
        Made middle = Make("CN=middle", Authority, root);
        Made leaf = Make("CN=leaf", Leaf, middle);
        await CheckAsync([leaf, middle], accepted: [[root], [middle], [leaf, root], [leaf, middle]], refused: [[leaf]]);
    }

    // 2. A certificate that signed itself, alone in tls_ca, is still a
    // server's certificate: asked its dates and what it is for.
    [Fact]
    public async Task AServersCertificateThatSignedItselfIsTaken()
    {
        Made self = Make("CN=self", Leaf, null);
        await CheckAsync([self], accepted: [[self]], refused: []);
    }

    [Fact]
    public async Task AServersCertificateThatSignedItselfIsAskedItsDates()
    {
        Made expired = Make("CN=self", Leaf with { Until = Now.AddDays(-1) }, null);
        await CheckAsync([expired], accepted: [], refused: [[expired]]);
    }

    [Fact]
    public async Task AServersCertificateThatSignedItselfIsAskedWhatItIsFor()
    {
        Made client = Make("CN=self", Leaf with { Usages = [ClientAuth] }, null);
        await CheckAsync([client], accepted: [], refused: [[client]]);
    }

    // 4. Its own issuer means signed by its own key: one named as its own
    // issuer and signed by another's is no authority alone, with or
    // without key identifiers, and with ones that name another.
    [Theory]
    [InlineData("none")]
    [InlineData("keys")]
    [InlineData("serial")]
    public async Task ACertificateNamedAsItsOwnIssuerButSignedByAnotherIsNoAuthority(string identifiers)
    {
        Made other = Make("CN=other", Authority, null);
        var impostor = new X500DistinguishedName("CN=impostor");
        Func<ECDsa, X509Extension>? authorityKeyId = identifiers switch
        {
            // Its own key named as its issuer's, with another's serial.
            "serial" => key => X509AuthorityKeyIdentifierExtension.Create(
                new X509SubjectKeyIdentifierExtension(new PublicKey(key), false).SubjectKeyIdentifierBytes.Span,
                impostor,
                other.Certificate.SerialNumberBytes.Span),
            _ => null,
        };
        Made made = Make("CN=impostor", Leaf with { KeyIds = identifiers != "none" }, impostor, other.Key, other.Certificate, authorityKeyId);
        await CheckAsync([made], accepted: [], refused: [[made]]);
    }

    // 5. What the server's certificate and each intermediate below the
    // authority are for: if they say, serverAuth among it; any use is not
    // that, and an empty list is for nothing.
    [Theory]
    [InlineData(AnyUsage)]
    [InlineData(ClientAuth)]
    [InlineData("")]
    public async Task TheServersCertificateMustBeForAServer(string usage)
    {
        Made root = Make("CN=root", Authority, null);
        Made leaf = Make("CN=leaf", Leaf with { Usages = usage == "" ? [] : [usage] }, root);
        await CheckAsync([leaf], accepted: [], refused: [[root]]);
    }

    [Theory]
    [InlineData(AnyUsage)]
    [InlineData(ClientAuth)]
    [InlineData("")]
    public async Task AnIntermediateMustBeForAServer(string usage)
    {
        Made root = Make("CN=root", Authority, null);
        Made middle = Make("CN=middle", Authority with { Usages = usage == "" ? [] : [usage] }, root);
        Made leaf = Make("CN=leaf", Leaf, middle);
        await CheckAsync([leaf, middle], accepted: [], refused: [[root]]);
    }

    [Fact]
    public async Task CertificatesForAServerAmongOtherUsesAreTaken()
    {
        Made root = Make("CN=root", Authority, null);
        Made middle = Make("CN=middle", Authority with { Usages = [ClientAuth, ServerAuth] }, root);
        Made leaf = Make("CN=leaf", Leaf with { Usages = [ClientAuth, ServerAuth] }, middle);
        await CheckAsync([leaf, middle], accepted: [[root], [middle]], refused: []);
    }

    // 6. nameConstraints are kept, the authority's of the file and an
    // intermediate's: a root for .example.test alone issues nothing for
    // localhost.
    [Fact]
    public async Task TheAuthoritysNameConstraintsAreKept()
    {
        Made root = Make("CN=root", Authority with { Constraints = Permitted([".example.test"], []) }, null);
        Made leaf = Make("CN=leaf", Leaf, root);
        await CheckAsync([leaf], accepted: [], refused: [[root]]);
    }

    [Fact]
    public async Task AnIntermediatesNameConstraintsAreKept()
    {
        Made root = Make("CN=root", Authority, null);
        Made middle = Make("CN=middle", Authority with { Constraints = Permitted([".example.test"], []) }, root);
        Made leaf = Make("CN=leaf", Leaf, middle);
        await CheckAsync([leaf, middle], accepted: [], refused: [[root], [middle]]);
    }

    [Fact]
    public async Task NameConstraintsThatPermitTheServersNamesAreMet()
    {
        byte[] constraints = Permitted([Name], [[127, 0, 0, 1, 255, 255, 255, 255]]);
        Made root = Make("CN=root", Authority with { Constraints = constraints }, null);
        Made middle = Make("CN=middle", Authority with { Constraints = constraints }, root);
        Made leaf = Make("CN=leaf", Leaf, middle);
        await CheckAsync([leaf, middle], accepted: [[root], [middle]], refused: []);
    }
}
