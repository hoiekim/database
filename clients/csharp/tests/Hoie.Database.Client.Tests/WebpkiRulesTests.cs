// R-O12, rule 17(d): the rules webpki verifies a server's certificate by,
// which the Rust client follows, each tried by a handshake with a server
// that serves certificates made here for it, and a tls_ca file of
// authorities made here too.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Formats.Asn1;
using System.IO;
using System.Linq;
using System.Net;
using System.Net.Security;
using System.Numerics;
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
    private const string MsSgc = "1.3.6.1.4.1.311.10.3.3";
    private const string NsSgc = "2.16.840.1.113730.4.1";
    private const string Name = "localhost";
    private const string Policies = "2.5.29.32";

    private static readonly DateTimeOffset Now = DateTimeOffset.UtcNow;
    private static int s_serial;

    public WebpkiRulesTests() => ServerFixture.NeedServer();

    /// <summary>
    /// A certificate made here, with its key: one of .NET's, or else one
    /// made here (<see cref="Own"/>) or by openssl (its PEM alone).
    /// </summary>
    private sealed class Made(X509Certificate2 certificate, AsymmetricAlgorithm? key, Func<byte[], byte[]?>? sign = null, string? keyPem = null)
    {
        public X509Certificate2 Certificate { get; } = certificate;

        public AsymmetricAlgorithm? Key { get; } = key;

        /// <summary>How it signs what it issues, where its key is not one of .NET's.</summary>
        public Func<byte[], byte[]?>? Sign { get; } = sign;

        public string Pem => Certificate.ExportCertificatePem() + "\n";

        public string KeyPem => keyPem ?? Key!.ExportPkcs8PrivateKeyPem() + "\n";
    }

    /// <summary>A key .NET would not make: its SubjectPublicKeyInfo, and how it signs (null where it cannot sign that).</summary>
    private sealed record Own(byte[] Spki, Func<byte[], byte[]?> Sign);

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

        /// <summary>Its version: 3, or 1 (which this writes with extensions all the same).</summary>
        public int Version { get; init; } = 3;

        /// <summary>Whether it has basicConstraints at all; with them, cA is <see cref="Authority"/> unless <see cref="Ca"/> says.</summary>
        public bool Basic { get; init; } = true;

        public bool? Ca { get; init; }

        public int? PathLength { get; init; }

        /// <summary>An extension marked critical besides the others, by its identifier.</summary>
        public string? Critical { get; init; }

        /// <summary>Its own key: of <see cref="Keys"/>.</summary>
        public string Key { get; init; } = "p256";

        /// <summary>How its issuer signs it: of <see cref="Algorithms"/>.</summary>
        public string Signed { get; init; } = "ecdsa-sha256";

        /// <summary>Whether it carries its extensions at all.</summary>
        public bool Extended { get; init; } = true;
    }

    private static readonly Shape Leaf = new() { Usages = [ServerAuth] };
    private static readonly Shape Authority = new() { Authority = true };

    private static readonly Dictionary<string, Func<AsymmetricAlgorithm>> Keys = new()
    {
        ["p256"] = () => ECDsa.Create(ECCurve.NamedCurves.nistP256),
        ["p384"] = () => ECDsa.Create(ECCurve.NamedCurves.nistP384),
        ["p521"] = () => ECDsa.Create(ECCurve.NamedCurves.nistP521),
        ["rsa1024"] = () => RSA.Create(1024),
        ["rsa2048"] = () => RSA.Create(2048),
    };

    private static Func<AsymmetricAlgorithm, byte[], byte[]> Ecdsa(HashAlgorithmName hash) =>
        (key, data) => ((ECDsa)key).SignData(data, hash, DSASignatureFormat.Rfc3279DerSequence);

    private static Func<AsymmetricAlgorithm, byte[], byte[]> Rsa(HashAlgorithmName hash, RSASignaturePadding padding) =>
        (key, data) => ((RSA)key).SignData(data, hash, padding);

    /// <summary>RSASSA-PSS with SHA-256, MGF1 with SHA-256 and a salt of 32, its hashes' parameters left out rather than NULL.</summary>
    private static byte[] PssWithoutNulls()
    {
        var writer = new AsnWriter(AsnEncodingRules.DER);
        using (writer.PushSequence())
        {
            writer.WriteObjectIdentifier("1.2.840.113549.1.1.10");
            using (writer.PushSequence())
            {
                using (writer.PushSequence(new Asn1Tag(TagClass.ContextSpecific, 0)))
                using (writer.PushSequence())
                {
                    writer.WriteObjectIdentifier("2.16.840.1.101.3.4.2.1");
                }
                using (writer.PushSequence(new Asn1Tag(TagClass.ContextSpecific, 1)))
                using (writer.PushSequence())
                {
                    writer.WriteObjectIdentifier("1.2.840.113549.1.1.8");
                    using (writer.PushSequence())
                    {
                        writer.WriteObjectIdentifier("2.16.840.1.101.3.4.2.1");
                    }
                }
                using (writer.PushSequence(new Asn1Tag(TagClass.ContextSpecific, 2)))
                {
                    writer.WriteInteger(32);
                }
            }
        }
        return writer.Encode();
    }

    /// <summary>How a certificate is signed: its AlgorithmIdentifier, as written, and the signature with the issuer's key.</summary>
    private static readonly Dictionary<string, (byte[] Identifier, Func<AsymmetricAlgorithm, byte[], byte[]> Sign)> Algorithms = new()
    {
        ["ecdsa-sha256"] = (Convert.FromHexString("300a06082a8648ce3d040302"), Ecdsa(HashAlgorithmName.SHA256)),
        ["ecdsa-sha384"] = (Convert.FromHexString("300a06082a8648ce3d040303"), Ecdsa(HashAlgorithmName.SHA384)),
        ["ecdsa-sha512"] = (Convert.FromHexString("300a06082a8648ce3d040304"), Ecdsa(HashAlgorithmName.SHA512)),
        ["ecdsa-sha1"] = (Convert.FromHexString("300906072a8648ce3d0401"), Ecdsa(HashAlgorithmName.SHA1)),
        ["rsa-sha256"] = (Convert.FromHexString("300d06092a864886f70d01010b0500"), Rsa(HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1)),
        ["rsa-sha256-bare"] = (Convert.FromHexString("300b06092a864886f70d01010b"), Rsa(HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1)),
        ["rsa-sha1"] = (Convert.FromHexString("300d06092a864886f70d0101050500"), Rsa(HashAlgorithmName.SHA1, RSASignaturePadding.Pkcs1)),
        ["pss-sha256"] = (Convert.FromHexString("304106092a864886f70d01010a3034a00f300d06096086480165030402010500a11c301a06092a864886f70d010108300d06096086480165030402010500a203020120"), Rsa(HashAlgorithmName.SHA256, RSASignaturePadding.Pss)),
        ["pss-sha256-bare"] = (PssWithoutNulls(), Rsa(HashAlgorithmName.SHA256, RSASignaturePadding.Pss)),
    };

    /// <summary>
    /// A certificate with <paramref name="shape"/>, issued by
    /// <paramref name="issuer"/>, or by itself if there is none.
    /// </summary>
    private static Made Make(string subject, Shape shape, Made? issuer, Own? own = null) =>
        Make(subject, shape, issuer?.Certificate.SubjectName, issuer?.Key, issuer?.Certificate, signWith: issuer?.Sign, own: own);

    private static Made Make(string subject, Shape shape, X500DistinguishedName? issuerName, AsymmetricAlgorithm? signer, X509Certificate2? issuer, Func<AsymmetricAlgorithm, X509Extension>? authorityKeyId = null, Func<byte[], byte[]?>? signWith = null, Own? own = null)
    {
        AsymmetricAlgorithm? key = own is null ? Keys[shape.Key]() : null;
        byte[] spki = own?.Spki ?? new PublicKey(key!).ExportSubjectPublicKeyInfo();
        var extensions = new List<X509Extension>();
        if (shape.Basic)
        {
            bool ca = shape.Ca ?? shape.Authority;
            extensions.Add(new X509BasicConstraintsExtension(ca, shape.PathLength is not null, shape.PathLength ?? 0, true));
        }
        extensions.Add(new X509KeyUsageExtension(shape.Authority ? X509KeyUsageFlags.KeyCertSign : X509KeyUsageFlags.DigitalSignature, true));
        if (!shape.Authority)
        {
            var names = new SubjectAlternativeNameBuilder();
            names.AddDnsName(Name);
            names.AddIpAddress(IPAddress.Loopback);
            extensions.Add(names.Build());
        }
        if (shape.Usages is string[] usages)
        {
            var oids = new OidCollection();
            foreach (string usage in usages)
            {
                oids.Add(new Oid(usage));
            }
            extensions.Add(new X509EnhancedKeyUsageExtension(oids, false));
        }
        if (shape.Constraints is byte[] constraints)
        {
            extensions.Add(new X509Extension("2.5.29.30", constraints, true));
        }
        if (shape.Critical is string critical)
        {
            // certificatePolicies of anyPolicy, or else a NULL.
            extensions.Add(new X509Extension(critical, Convert.FromHexString(critical == Policies ? "300830060604551d2000" : "0500"), true));
        }
        if (shape.KeyIds)
        {
            extensions.Add(new X509SubjectKeyIdentifierExtension(SHA1.HashData(KeyBits(spki)), false));
            if (authorityKeyId is not null)
            {
                extensions.Add(authorityKeyId(key!));
            }
            else if (issuer is not null)
            {
                extensions.Add(X509AuthorityKeyIdentifierExtension.CreateFromCertificate(issuer, includeKeyIdentifier: true, includeIssuerAndSerial: false));
            }
        }
        (byte[] algorithm, Func<AsymmetricAlgorithm, byte[], byte[]> sign) = Algorithms[shape.Signed];
        Func<byte[], byte[]?> signing = signWith ?? (signer is null ? own?.Sign : null) ?? (data => sign(signer ?? key!, data));
        var name = new X500DistinguishedName(subject);
        byte[] Signed(int serial)
        {
            var tbs = new AsnWriter(AsnEncodingRules.DER);
            using (tbs.PushSequence())
            {
                if (shape.Version == 3)
                {
                    using (tbs.PushSequence(new Asn1Tag(TagClass.ContextSpecific, 0)))
                    {
                        tbs.WriteInteger(2);
                    }
                }
                tbs.WriteInteger(serial);
                tbs.WriteEncodedValue(algorithm);
                tbs.WriteEncodedValue((issuerName ?? name).RawData);
                using (tbs.PushSequence())
                {
                    tbs.WriteUtcTime(Now.AddDays(-2));
                    tbs.WriteUtcTime(shape.Until ?? Now.AddDays(30));
                }
                tbs.WriteEncodedValue(name.RawData);
                tbs.WriteEncodedValue(spki);
                if (shape.Extended)
                {
                    using (tbs.PushSequence(new Asn1Tag(TagClass.ContextSpecific, 3)))
                    using (tbs.PushSequence())
                    {
                        foreach (X509Extension extension in extensions)
                        {
                            using (tbs.PushSequence())
                            {
                                tbs.WriteObjectIdentifier(extension.Oid!.Value!);
                                if (extension.Critical)
                                {
                                    tbs.WriteBoolean(true);
                                }
                                tbs.WriteOctetString(extension.RawData);
                            }
                        }
                    }
                }
            }
            return tbs.Encode();
        }
        // A key that cannot sign every message (an even exponent's) is
        // given another serial number until it can.
        byte[] signed;
        byte[]? signature;
        do
        {
            signed = Signed(Interlocked.Increment(ref s_serial) + 0x1000);
            signature = signing(signed);
        }
        while (signature is null);
        var whole = new AsnWriter(AsnEncodingRules.DER);
        using (whole.PushSequence())
        {
            whole.WriteEncodedValue(signed);
            whole.WriteEncodedValue(algorithm);
            whole.WriteBitString(signature);
        }
        return new Made(new X509Certificate2(whole.Encode()), key, own?.Sign);
    }

    /// <summary>The key of a SubjectPublicKeyInfo, as its bits.</summary>
    private static byte[] KeyBits(byte[] spki)
    {
        AsnReader info = new AsnReader(spki, AsnEncodingRules.DER).ReadSequence();
        info.ReadEncodedValue();
        return info.ReadBitString(out _);
    }

    /// <summary>
    /// A P-256 or P-384 key whose point is written compressed, or hybrid
    /// (both coordinates after 6 or 7), which ring will not read; it signs
    /// with SHA-256.
    /// </summary>
    private static Own Compressed(bool hybrid = false, string curve = "p256")
    {
        var key = (ECDsa)Keys[curve]();
        ECParameters point = key.ExportParameters(false);
        byte odd = (byte)(point.Q.Y![^1] & 1);
        byte[] written = hybrid ? [(byte)(6 | odd), .. point.Q.X!, .. point.Q.Y!] : [(byte)(2 | odd), .. point.Q.X!];
        var writer = new AsnWriter(AsnEncodingRules.DER);
        using (writer.PushSequence())
        {
            writer.WriteEncodedValue(Convert.FromHexString(curve == "p256" ? "301306072a8648ce3d020106082a8648ce3d030107" : "301006072a8648ce3d020106052b81040022"));
            writer.WriteBitString(written);
        }
        return new Own(writer.Encode(), data => key.SignData(data, HashAlgorithmName.SHA256, DSASignatureFormat.Rfc3279DerSequence));
    }

    /// <summary>
    /// An RSA key of 2048 bits whose exponent, 65537, is written with a
    /// needless 0x00 before it (02 04 00 01 00 01), which ring will not
    /// read; or, with <paramref name="negativeModulus"/>, one of 3072 bits
    /// whose modulus is written without the 0x00 its top bit needs
    /// (02 82 01 80 and 384 bytes), so that it reads as negative, and whose
    /// exponent is written as it should be. It signs with PKCS#1 and SHA-256.
    /// </summary>
    private static Own PaddedExponent(bool negativeModulus = false)
    {
        var key = RSA.Create(negativeModulus ? 3072 : 2048);
        RSAParameters parameters = key.ExportParameters(false);
        Assert.Equal([1, 0, 1], parameters.Exponent!);
        var numbers = new AsnWriter(AsnEncodingRules.DER);
        using (numbers.PushSequence())
        {
            if (negativeModulus)
            {
                Assert.Equal(384, parameters.Modulus!.Length);
                Assert.True(parameters.Modulus[0] >= 0x80);
                numbers.WriteEncodedValue([0x02, 0x82, 0x01, 0x80, .. parameters.Modulus]);
                numbers.WriteEncodedValue(Convert.FromHexString("0203010001"));
            }
            else
            {
                numbers.WriteIntegerUnsigned(parameters.Modulus!);
                numbers.WriteEncodedValue(Convert.FromHexString("020400010001"));
            }
        }
        var writer = new AsnWriter(AsnEncodingRules.DER);
        using (writer.PushSequence())
        {
            writer.WriteEncodedValue(Convert.FromHexString("300d06092a864886f70d0101010500"));
            writer.WriteBitString(numbers.Encode());
        }
        return new Own(writer.Encode(), data => key.SignData(data, HashAlgorithmName.SHA256, RSASignaturePadding.Pkcs1));
    }

    private static BigInteger Inverse(BigInteger value, BigInteger modulus)
    {
        (BigInteger r0, BigInteger r1, BigInteger t0, BigInteger t1) = (modulus, BigInteger.Remainder(value, modulus), 0, 1);
        while (!r1.IsZero)
        {
            BigInteger q = r0 / r1;
            (r0, r1, t0, t1) = (r1, r0 - q * r1, t1, t0 - q * t1);
        }
        return r0.IsOne ? (t0 % modulus + modulus) % modulus : throw new ArgumentException("not invertible");
    }

    /// <summary>
    /// An RSA key with any exponent, which .NET would not make: the
    /// product of <paramref name="count"/> primes of 1024 bits, signing
    /// with PKCS#1 and SHA-256. An even exponent must be twice an odd one,
    /// and signs only what is a square modulo each prime (else null).
    /// </summary>
    private static Own RawRsa(BigInteger exponent, int count)
    {
        BigInteger odd = exponent.IsEven ? exponent / 2 : exponent;
        var primes = new List<BigInteger>();
        while (primes.Count < count)
        {
            using var made = RSA.Create(2048);
            RSAParameters parameters = made.ExportParameters(true);
            foreach (byte[] bytes in new[] { parameters.P!, parameters.Q! })
            {
                var prime = new BigInteger(bytes, isUnsigned: true, isBigEndian: true);
                if (primes.Count < count && BigInteger.GreatestCommonDivisor(odd, prime - 1).IsOne && (!exponent.IsEven || prime % 4 == 3))
                {
                    primes.Add(prime);
                }
            }
        }
        BigInteger modulus = primes.Aggregate(BigInteger.One, (product, prime) => product * prime);
        int length = (int)((modulus.GetBitLength() + 7) / 8);
        var key = new AsnWriter(AsnEncodingRules.DER);
        using (key.PushSequence())
        {
            key.WriteInteger(modulus);
            key.WriteInteger(exponent);
        }
        var writer = new AsnWriter(AsnEncodingRules.DER);
        using (writer.PushSequence())
        {
            writer.WriteEncodedValue(Convert.FromHexString("300d06092a864886f70d0101010500"));
            writer.WriteBitString(key.Encode());
        }
        byte[]? Sign(byte[] data)
        {
            byte[] info = [.. Convert.FromHexString("3031300d060960864801650304020105000420"), .. SHA256.HashData(data)];
            byte[] encoded = new byte[length];
            encoded[1] = 1;
            encoded.AsSpan(2, length - info.Length - 3).Fill(0xff);
            info.CopyTo(encoded, length - info.Length);
            var message = new BigInteger(encoded, isUnsigned: true, isBigEndian: true);
            BigInteger signature = BigInteger.Zero;
            foreach (BigInteger prime in primes)
            {
                BigInteger root = BigInteger.ModPow(message, Inverse(odd, prime - 1), prime);
                if (exponent.IsEven)
                {
                    root = BigInteger.ModPow(root, (prime + 1) / 4, prime);
                }
                BigInteger rest = modulus / prime;
                signature += root * rest * Inverse(rest, prime);
            }
            signature %= modulus;
            if (BigInteger.ModPow(signature, exponent, modulus) != message)
            {
                return null;
            }
            byte[] bytes = signature.ToByteArray(isUnsigned: true, isBigEndian: true);
            return [.. new byte[length - bytes.Length], .. bytes];
        }
        return new Own(writer.Encode(), Sign);
    }

    private static readonly Lazy<Own> s_huge = new(() => RawRsa(65537, 9));

    /// <summary>
    /// Certificates made by openssl in <paramref name="dir"/>, each of a
    /// key of its kind (ed25519 or p256), issued by the one before it, the
    /// first by itself: an authority, and the last a server's certificate
    /// for localhost and 127.0.0.1 unless it is the only one.
    /// </summary>
    private static Made[] OpenSsl(string dir, params string[] keys)
    {
        File.WriteAllText(Path.Combine(dir, "ext.cnf"), """
            [root]
            basicConstraints=critical,CA:TRUE
            keyUsage=critical,keyCertSign
            subjectKeyIdentifier=hash
            [ca]
            basicConstraints=critical,CA:TRUE
            keyUsage=critical,keyCertSign
            subjectKeyIdentifier=hash
            authorityKeyIdentifier=keyid
            [leaf]
            basicConstraints=critical,CA:FALSE
            keyUsage=critical,digitalSignature
            extendedKeyUsage=serverAuth
            subjectAltName=DNS:localhost,IP:127.0.0.1
            subjectKeyIdentifier=hash
            authorityKeyIdentifier=keyid
            """);
        void Run(params string[] arguments)
        {
            var start = new ProcessStartInfo("openssl") { RedirectStandardError = true, RedirectStandardOutput = true, WorkingDirectory = dir };
            foreach (string argument in arguments)
            {
                start.ArgumentList.Add(argument);
            }
            using Process openssl = Process.Start(start)!;
            string errors = openssl.StandardError.ReadToEnd();
            openssl.StandardOutput.ReadToEnd();
            openssl.WaitForExit();
            Assert.True(openssl.ExitCode == 0, $"openssl {string.Join(' ', arguments)}: {errors}");
        }
        var made = new List<Made>();
        for (int at = 0; at < keys.Length; at++)
        {
            string me = $"c{at}", issuer = $"c{at - 1}";
            Run(["genpkey", "-out", $"{me}.key", .. keys[at] == "ed25519" ? ["-algorithm", "ed25519"] : new[] { "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256" }]);
            Run("req", "-new", "-key", $"{me}.key", "-subj", $"/CN={me}", "-out", $"{me}.csr");
            string section = at == 0 ? "root" : at == keys.Length - 1 ? "leaf" : "ca";
            string[] signer = at == 0 ? ["-signkey", $"{me}.key"] : ["-CA", $"{issuer}.pem", "-CAkey", $"{issuer}.key"];
            Run(["x509", "-req", "-in", $"{me}.csr", "-days", "30", "-set_serial", $"{Interlocked.Increment(ref s_serial) + 0x1000}", "-extfile", "ext.cnf", "-extensions", section, "-out", $"{me}.pem", .. signer]);
            var certificate = new X509Certificate2Collection();
            certificate.ImportFromPemFile(Path.Combine(dir, $"{me}.pem"));
            made.Add(new Made(certificate[0], null, keyPem: File.ReadAllText(Path.Combine(dir, $"{me}.key"))));
        }
        return [.. made];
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
            await File.WriteAllTextAsync(key, served[0].KeyPem);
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
        Func<AsymmetricAlgorithm, X509Extension>? authorityKeyId = identifiers switch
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

    // 6b-10. The rules webpki holds each certificate below the authority
    // to (the server's own, each intermediate, and one alone in tls_ca,
    // which is its own authority): its own nameConstraints alone; serverAuth
    // itself, and no Server Gated Cryptography in its place; the
    // signatures and keys the Rust client takes; basicConstraints, its
    // path length and version 3; no critical extension it does not know.
    // The authority itself is not asked them. The server itself will not
    // serve a certificate of its own that is not version 3, marks an
    // extension critical that webpki does not know, or has a key it
    // cannot sign with: an intermediate stands for it in those rows.
    [Theory]
    [InlineData("lone-constrained")]
    [InlineData("leaf-ms-sgc")]
    [InlineData("leaf-ns-sgc")]
    [InlineData("middle-ms-sgc")]
    [InlineData("lone-ms-sgc")]
    [InlineData("leaf-ecdsa-sha1")]
    [InlineData("leaf-ecdsa-sha512")]
    [InlineData("leaf-rsa-sha1")]
    [InlineData("leaf-pss-bare")]
    [InlineData("middle-ecdsa-sha512")]
    [InlineData("lone-ecdsa-sha512")]
    [InlineData("root-rsa1024")]
    [InlineData("root-p521")]
    [InlineData("taken-pss-p384-sha256")]
    [InlineData("taken-p256-sha384")]
    [InlineData("taken-rsa-bare")]
    [InlineData("taken-lone-rsa-bare")]
    [InlineData("leaf-ca")]
    [InlineData("lone-ca")]
    [InlineData("middle-no-basic")]
    [InlineData("middle-v1")]
    [InlineData("path-length")]
    [InlineData("taken-path-length")]
    [InlineData("middle-critical")]
    [InlineData("taken-root-critical")]
    [InlineData("taken-root-sha1")]
    [InlineData("taken-root-v1")]
    [InlineData("taken-ed25519-root")]
    [InlineData("taken-ed25519-middle")]
    [InlineData("taken-ed25519-leaf")]
    [InlineData("root-p256-compressed")]
    [InlineData("root-p256-hybrid")]
    [InlineData("root-p384-compressed")]
    [InlineData("root-p384-hybrid")]
    [InlineData("middle-rsa-exponent-padded")]
    [InlineData("middle-rsa-modulus-negative")]
    [InlineData("root-rsa-exponent-1")]
    [InlineData("root-rsa-exponent-even")]
    [InlineData("root-rsa-exponent-big")]
    [InlineData("taken-rsa-exponent-3")]
    [InlineData("taken-rsa-exponent-largest")]
    [InlineData("root-rsa-9216")]
    [InlineData("taken-six-intermediates")]
    [InlineData("seven-intermediates")]
    public async Task EachCertificateBelowTheAuthorityKeepsWebpkisRules(string row)
    {
        Made root = Make("CN=root", Authority, null);
        Made rsa = Make("CN=root", Authority with { Key = "rsa2048", Signed = "rsa-sha256" }, null);
        Made Lone(Shape shape) => Make("CN=self", shape, null);
        Made LeafOf(Made issuer, Shape shape) => Make("CN=leaf", shape, issuer);
        Task Refused(Made[] served, Made authority) => CheckAsync(served, accepted: [], refused: [[authority]]);
        Task Accepted(Made[] served, Made authority) => CheckAsync(served, accepted: [[authority]], refused: []);
        Made middle;
        switch (row)
        {
            case "lone-constrained":
                Made constrained = Lone(Leaf with { Constraints = Permitted([".example.test"], []) });
                await Refused([constrained], constrained);
                break;
            case "leaf-ms-sgc":
                await Refused([LeafOf(root, Leaf with { Usages = [MsSgc] })], root);
                break;
            case "leaf-ns-sgc":
                await Refused([LeafOf(root, Leaf with { Usages = [NsSgc] })], root);
                break;
            case "middle-ms-sgc":
                middle = Make("CN=middle", Authority with { Usages = [MsSgc] }, root);
                await Refused([LeafOf(middle, Leaf), middle], root);
                break;
            case "lone-ms-sgc":
                Made sgc = Lone(Leaf with { Usages = [MsSgc] });
                await Refused([sgc], sgc);
                break;
            case "leaf-ecdsa-sha1":
                await Refused([LeafOf(root, Leaf with { Signed = "ecdsa-sha1" })], root);
                break;
            case "leaf-ecdsa-sha512":
                await Refused([LeafOf(root, Leaf with { Signed = "ecdsa-sha512" })], root);
                break;
            case "leaf-rsa-sha1":
                await Refused([LeafOf(rsa, Leaf with { Signed = "rsa-sha1" })], rsa);
                break;
            case "leaf-pss-bare":
                await Refused([LeafOf(rsa, Leaf with { Signed = "pss-sha256-bare" })], rsa);
                break;
            case "middle-ecdsa-sha512":
                middle = Make("CN=middle", Authority with { Signed = "ecdsa-sha512" }, root);
                // The authority is the first of the file above the server's
                // certificate: the intermediate, beside the root too.
                await CheckAsync([LeafOf(middle, Leaf), middle], accepted: [[middle], [root, middle]], refused: [[root]]);
                break;
            case "lone-ecdsa-sha512":
                Made sha512 = Lone(Leaf with { Signed = "ecdsa-sha512" });
                await Refused([sha512], sha512);
                break;
            case "root-rsa1024":
                Made small = Make("CN=root", Authority with { Key = "rsa1024", Signed = "rsa-sha256" }, null);
                await Refused([LeafOf(small, Leaf with { Signed = "rsa-sha256" })], small);
                break;
            case "root-p521":
                Made p521 = Make("CN=root", Authority with { Key = "p521", Signed = "ecdsa-sha512" }, null);
                await Refused([LeafOf(p521, Leaf with { Signed = "ecdsa-sha384" })], p521);
                break;
            case "taken-pss-p384-sha256":
                middle = Make("CN=middle", Authority with { Key = "p384", Signed = "pss-sha256" }, rsa);
                await Accepted([LeafOf(middle, Leaf), middle], rsa);
                break;
            case "taken-p256-sha384":
                await Accepted([LeafOf(root, Leaf with { Signed = "ecdsa-sha384" })], root);
                break;
            case "taken-rsa-bare":
                await Accepted([LeafOf(rsa, Leaf with { Signed = "rsa-sha256-bare" })], rsa);
                break;
            case "taken-lone-rsa-bare":
                Made bare = Lone(Leaf with { Key = "rsa2048", Signed = "rsa-sha256-bare" });
                await Accepted([bare], bare);
                break;
            case "leaf-ca":
                await Refused([LeafOf(root, Leaf with { Ca = true })], root);
                break;
            case "lone-ca":
                Made ca = Lone(Leaf with { Ca = true });
                await Refused([ca], ca);
                break;
            case "middle-no-basic":
                middle = Make("CN=middle", Authority with { Basic = false }, root);
                await Refused([LeafOf(middle, Leaf), middle], root);
                break;
            case "middle-v1":
                middle = Make("CN=middle", Authority with { Version = 1 }, root);
                await Refused([LeafOf(middle, Leaf), middle], root);
                break;
            case "path-length":
            case "taken-path-length":
                Made upper = Make("CN=upper", Authority with { PathLength = row == "path-length" ? 0 : 1 }, root);
                Made lower = Make("CN=lower", Authority, upper);
                Made[] served = [LeafOf(lower, Leaf), lower, upper];
                await (row == "path-length" ? Refused(served, root) : Accepted(served, root));
                break;
            case "middle-critical":
                middle = Make("CN=middle", Authority with { Critical = Policies }, root);
                await Refused([LeafOf(middle, Leaf), middle], root);
                break;
            case "taken-root-critical":
                Made policies = Make("CN=root", Authority with { Critical = Policies }, null);
                await Accepted([LeafOf(policies, Leaf)], policies);
                break;
            case "taken-root-sha1":
                Made sha1 = Make("CN=root", Authority with { Signed = "ecdsa-sha1" }, null);
                await Accepted([LeafOf(sha1, Leaf)], sha1);
                break;
            case "taken-root-v1":
                Made v1 = Make("CN=root", Authority with { Version = 1, Extended = false }, null);
                await Accepted([LeafOf(v1, Leaf with { KeyIds = false })], v1);
                break;
            // Ed25519 keys, which the system will not export, made by
            // openssl: the root's, an intermediate's, and the server's under
            // a P-256 root.
            case "taken-ed25519-root":
            case "taken-ed25519-middle":
            case "taken-ed25519-leaf":
                string dir = Directory.CreateTempSubdirectory("database-csharp-openssl-").FullName;
                try
                {
                    Made[] issued = OpenSsl(dir, row switch
                    {
                        "taken-ed25519-root" => ["ed25519", "p256"],
                        "taken-ed25519-middle" => ["p256", "ed25519", "p256"],
                        _ => ["p256", "ed25519"],
                    });
                    await Accepted([.. issued.Skip(1).Reverse()], issued[0]);
                }
                finally
                {
                    Directory.Delete(dir, recursive: true);
                }
                break;
            // 11. Keys as ring reads them, the authority's too.
            case "root-p256-compressed":
            case "root-p256-hybrid":
            case "root-p384-compressed":
            case "root-p384-hybrid":
                Made compressed = Make("CN=root", Authority, null, Compressed(row.EndsWith("hybrid", StringComparison.Ordinal), row[5..9]));
                await Refused([LeafOf(compressed, Leaf)], compressed);
                break;
            // 14. An RSA key's integers as ring reads them: the same
            // exponent, written with a byte too many.
            case "middle-rsa-exponent-padded":
                middle = Make("CN=middle", Authority, root, PaddedExponent());
                await Refused([LeafOf(middle, Leaf with { Signed = "rsa-sha256" }), middle], root);
                break;
            // The modulus written with a byte too few, so that it reads as
            // a negative number.
            case "middle-rsa-modulus-negative":
                middle = Make("CN=middle", Authority, root, PaddedExponent(negativeModulus: true));
                await Refused([LeafOf(middle, Leaf with { Signed = "rsa-sha256" }), middle], root);
                break;
            case "root-rsa-exponent-1":
            case "root-rsa-exponent-even":
            case "root-rsa-exponent-big":
            case "taken-rsa-exponent-3":
            case "taken-rsa-exponent-largest":
            case "root-rsa-9216":
                Own own = row switch
                {
                    "root-rsa-exponent-1" => RawRsa(1, 2),
                    "root-rsa-exponent-even" => RawRsa(65538, 2),
                    "root-rsa-exponent-big" => RawRsa((BigInteger.One << 33) + 1, 2),
                    "taken-rsa-exponent-3" => RawRsa(3, 2),
                    "taken-rsa-exponent-largest" => RawRsa((BigInteger.One << 33) - 1, 2),
                    _ => s_huge.Value,
                };
                Made raw = Make("CN=root", Authority with { Signed = "rsa-sha256" }, null, own);
                Made[] rawServed = [LeafOf(raw, Leaf with { Signed = "rsa-sha256" })];
                await (row.StartsWith("taken", StringComparison.Ordinal) ? Accepted(rawServed, raw) : Refused(rawServed, raw));
                break;
            // 12. No more than six intermediates.
            case "taken-six-intermediates":
            case "seven-intermediates":
                Made[] path = Under(root, row == "seven-intermediates" ? 7 : 6);
                await (row == "seven-intermediates" ? Refused(path, root) : Accepted(path, root));
                break;
            default:
                throw new ArgumentException(row);
        }
    }

    /// <summary>A server's certificate under <paramref name="count"/> intermediates under <paramref name="root"/>, served with them.</summary>
    private static Made[] Under(Made root, int count)
    {
        var issuers = new List<Made> { root };
        for (int at = 0; at < count; at++)
        {
            issuers.Add(Make($"CN=middle{at}", Authority, issuers[^1]));
        }
        return [Make("CN=leaf", Leaf, issuers[^1]), .. issuers.Skip(1).Reverse()];
    }

    // 13. A key webpki distrusts (one of eMudhra's G3 intermediates'),
    // anywhere in the chain, the authority included. No one holds those
    // keys, so the chain check is asked of chains whose certificates carry
    // one in place of their own: what the key signed does not verify, but
    // the chain is built all the same.
    [Fact]
    public void AKeyWebpkiDistrustsIsRefusedAnywhereInTheChain()
    {
        byte[] distrusted = Convert.FromHexString(
            "3076301006072a8648ce3d020106052b8104002203620004e79ed9c04a9773c4735e51111da85ac2bd5e64ab374b80e1" +
            "2cbc2038ec1e4f0e3b812fc9859e1e67afb04e2f8bc97f7485ba65aa911ee8a4e45b62d5cc03d56be678b3c38cb4dc93" +
            "7ca2460e238453c892935d29d44f91e15606b63ccedab468");
        Assert.Equal("ebed6475c2c2d80fcb199f3fe8dd6e6b3ce60b77eb15d4e42c3dec0c6f5b5105", Convert.ToHexString(SHA256.HashData(distrusted)).ToLowerInvariant());
        using var other = ECDsa.Create(ECCurve.NamedCurves.nistP384);
        var own = new Own(distrusted, data => other.SignData(data, HashAlgorithmName.SHA256, DSASignatureFormat.Rfc3279DerSequence));
        var context = new TlsContext(new Tls());
        bool Kept(params Made[] path)
        {
            using var chain = new X509Chain();
            chain.ChainPolicy.TrustMode = X509ChainTrustMode.CustomRootTrust;
            chain.ChainPolicy.RevocationMode = X509RevocationMode.NoCheck;
            chain.ChainPolicy.CustomTrustStore.Add(path[^1].Certificate);
            chain.ChainPolicy.ExtraStore.AddRange(path[1..^1].Select(made => made.Certificate).ToArray());
            chain.Build(path[0].Certificate);
            Assert.Equal(path.Select(made => made.Certificate.Thumbprint), chain.ChainElements.Select(element => element.Certificate.Thumbprint));
            return context.Trusted(chain, SslPolicyErrors.None);
        }
        Made root = Make("CN=root", Authority, null);
        Made middle = Make("CN=middle", Authority, root);
        Assert.True(Kept(Make("CN=leaf", Leaf, middle), middle, root));
        Assert.False(Kept(Make("CN=leaf", Leaf, middle, own), middle, root));
        Made distrustedMiddle = Make("CN=middle", Authority, root, own);
        Assert.False(Kept(Make("CN=leaf", Leaf, distrustedMiddle), distrustedMiddle, root));
        Made distrustedRoot = Make("CN=root", Authority, null, own);
        Made under = Make("CN=middle", Authority, distrustedRoot);
        Assert.False(Kept(Make("CN=leaf", Leaf, under), under, distrustedRoot));
    }

    // With the system's authorities (tls=on) the same rules are kept: the
    // chain is built here against a root the system would trust, since a
    // test cannot add one to it.
    [Fact]
    public void WithTheSystemsAuthoritiesTheSameRulesAreKept()
    {
        Made root = Make("CN=root", Authority, null);
        var context = new TlsContext(new Tls());
        bool Trusted(Made authority, params Made[] served)
        {
            using var chain = new X509Chain();
            chain.ChainPolicy.TrustMode = X509ChainTrustMode.CustomRootTrust;
            chain.ChainPolicy.RevocationMode = X509RevocationMode.NoCheck;
            chain.ChainPolicy.CustomTrustStore.Add(authority.Certificate);
            chain.ChainPolicy.ExtraStore.AddRange(served.Skip(1).Select(made => made.Certificate).ToArray());
            Assert.True(chain.Build(served[0].Certificate));
            return context.Trusted(chain, SslPolicyErrors.None);
        }
        Assert.True(Trusted(root, Make("CN=leaf", Leaf, root)));
        Assert.False(Trusted(root, Make("CN=leaf", Leaf with { Signed = "ecdsa-sha512" }, root)));
        Assert.False(Trusted(root, Make("CN=leaf", Leaf with { Ca = true }, root)));
        // The authority is not asked its signature or its version.
        Made sha1 = Make("CN=root", Authority with { Signed = "ecdsa-sha1" }, null);
        Assert.True(Trusted(sha1, Make("CN=leaf", Leaf, sha1)));
        Made v1 = Make("CN=root", Authority with { Version = 1, Extended = false }, null);
        Assert.True(Trusted(v1, Make("CN=leaf", Leaf with { KeyIds = false }, v1)));
        Made compressed = Make("CN=root", Authority, null, Compressed());
        Assert.False(Trusted(compressed, Make("CN=leaf", Leaf, compressed)));
        Assert.True(Trusted(root, Under(root, 6)));
        Assert.False(Trusted(root, Under(root, 7)));
        string dir = Directory.CreateTempSubdirectory("database-csharp-openssl-").FullName;
        try
        {
            Made[] issued = OpenSsl(dir, "ed25519", "p256");
            Assert.True(Trusted(issued[0], issued[1]));
        }
        finally
        {
            Directory.Delete(dir, recursive: true);
        }
    }
}
