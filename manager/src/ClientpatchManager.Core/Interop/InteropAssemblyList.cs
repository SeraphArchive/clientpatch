using System.Security.Cryptography;
using System.Text;
using System.Text.Json;

namespace ClientpatchManager.Core.Interop;

/// <summary>
/// The rule for the interop marker's <c>assemblyListSha256</c> written by
/// <see cref="InteropService"/>. It is a digest of a transcript, not of a directory listing: for
/// each top-level assembly, in destination-basename order under
/// <see cref="StringComparer.OrdinalIgnoreCase"/>, append <c>basename\n&lt;lowercase sha256 of the
/// bytes&gt;\n</c> (LF), then return the lowercase SHA-256 of the transcript's UTF-8 bytes (no BOM).
/// Basename casing is preserved verbatim while the sort ignores case.
/// </summary>
/// <remarks>
/// <para>Inputs are the files that are about to be promoted (the staged copies), never whatever
/// happens to be live in a destination directory.</para>
/// <para>A name must be non-empty, end in a <c>.dll</c> suffix, and be unique ignoring case; the
/// transcript records the basename verbatim. The Rust loader's writer additionally refuses
/// non-ASCII basenames (it cannot prove that .NET's per-character
/// <see cref="StringComparer.OrdinalIgnoreCase"/> and Rust's Unicode fold order the same way); this
/// rule does not, so a non-ASCII basename can produce a marker the Rust writer would refuse.</para>
/// </remarks>
public static class InteropAssemblyList {
    /// <summary>
    /// The digest for staged copies already on disk. Each file is read exactly once.
    /// </summary>
    public static string Digest(IReadOnlyList<(string Name, string Path)> dlls) {
        ArgumentNullException.ThrowIfNull(dlls);
        var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var digests = new List<(string Name, string Sha256)>(dlls.Count);
        foreach (var (name, path) in dlls) {
            if (string.IsNullOrEmpty(name))
                throw new InvalidDataException("An assembly name is required for the assembly list.");
            if (!IsAssemblyName(name))
                throw new InvalidDataException($"'{name}' is not a top-level .dll assembly name.");
            if (!seen.Add(name))
                throw new InvalidDataException($"Staged interop has case-insensitive duplicate assembly names ('{name}'); the assembly list cannot be proven.");
            using var stream = File.OpenRead(path);
            digests.Add((name, Convert.ToHexString(SHA256.HashData(stream)).ToLowerInvariant()));
        }
        var transcript = new StringBuilder();
        foreach (var (name, sha) in digests.OrderBy(static d => d.Name, StringComparer.OrdinalIgnoreCase))
            transcript.Append(name).Append('\n').Append(sha).Append('\n');
        return Convert.ToHexString(SHA256.HashData(Encoding.UTF8.GetBytes(transcript.ToString()))).ToLowerInvariant();
    }

    /// <summary>
    /// The exact marker document as one line, serialized with <see cref="JsonSerializer"/> and no
    /// options. Write the returned text with UTF-8 and no BOM.
    /// </summary>
    public static string Marker(string buildId, string assemblyListSha256) =>
        JsonSerializer.Serialize(new { build_id = buildId, assemblyListSha256 });

    static bool IsAssemblyName(string name) {
        var dot = name.LastIndexOf('.');
        return dot >= 0 && dot < name.Length - 1
            && name.AsSpan(dot + 1).Equals("dll", StringComparison.OrdinalIgnoreCase);
    }
}
