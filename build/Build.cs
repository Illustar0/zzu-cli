using System.Formats.Tar;
using System.IO.Compression;
using System.Security.Cryptography;
using System.Text.Json;
using Fallout.Common;
using Fallout.Common.IO;
using Fallout.Common.Tooling;
using Serilog;

class Build : FalloutBuild
{
    public static int Main() => Execute<Build>(build => build.Check);

    [Parameter("Rust target triple to package")]
    readonly string Platform = "";

    [Parameter("Comma-separated Rust targets for the CI matrix; empty selects all")]
    readonly string Platforms = "";

    [PathVariable]
    readonly Tool Cargo = null!;

    [PathVariable]
    readonly Tool Rustup = null!;

    static readonly JsonSerializerOptions JsonOptions = new()
    {
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower
    };

    BuildSettings? settings;

    BuildSettings Settings => settings ??= JsonSerializer.Deserialize<BuildSettings>(
        File.ReadAllText(RootDirectory / "build/platforms.json"), JsonOptions)!;

    PlatformDefinition GetPlatform(string target) => Settings.Platforms.FirstOrDefault(platform => platform.Target == target)
        ?? throw new ArgumentException($"Unsupported Rust target: {target}");

    AbsolutePath DistDirectory => RootDirectory / "dist";
    AbsolutePath CargoTargetDirectory => RootDirectory / "target/package-build" / Platform;
    AbsolutePath BuildDirectory => CargoTargetDirectory / Platform / "release";
    AbsolutePath PackageDirectory => DistDirectory / $"zzu-{Platform}";

    Target Format => target => target
        .Executes(() => Cargo("fmt --all -- --check", workingDirectory: RootDirectory, logger: LogToolOutput));

    Target Lint => target => target
        .After(Format)
        .Executes(() => Cargo("clippy --all-targets --all-features --locked -- -D warnings", workingDirectory: RootDirectory, logger: LogToolOutput));

    Target Test => target => target
        .After(Lint)
        .Executes(() => Cargo("test --locked", workingDirectory: RootDirectory, logger: LogToolOutput));

    Target Check => target => target
        .DependsOn(Format, Lint, Test);

    Target Matrix => target => target
        .Executes(() =>
        {
            var platforms = string.IsNullOrWhiteSpace(Platforms)
                ? Settings.Platforms
                : Platforms.Split(',', StringSplitOptions.TrimEntries).Distinct().Select(GetPlatform).ToArray();
            var matrix = JsonSerializer.Serialize(new
            {
                include = platforms.Select(platform => new
                {
                    target = platform.Target,
                    runner = platform.Runner
                })
            });
            Log.Information("{Matrix}", matrix);
            SetGitHubOutput("matrix", matrix);
        });

    Target Toolchain => target => target
        .Requires(() => Platform)
        .Executes(() =>
        {
            var platform = GetPlatform(Platform);
            Rustup($"target add {Platform}", workingDirectory: RootDirectory, logger: LogToolOutput);
            if (platform.Builder == BuildBackend.Cross)
                Cargo("install cross --git https://github.com/cross-rs/cross --locked", workingDirectory: RootDirectory, logger: LogToolOutput);
        });

    Target Compile => target => target
        .DependsOn(Toolchain)
        .Executes(() =>
        {
            var platform = GetPlatform(Platform);
            var environment = EnvironmentInfo.Variables.ToDictionary(variable => variable.Key, variable => variable.Value);
            foreach (var (name, value) in platform.Environment)
                environment[name] = value;
            environment["CARGO_TARGET_DIR"] = CargoTargetDirectory;
            var inheritedFlags = Environment.GetEnvironmentVariable("CARGO_ENCODED_RUSTFLAGS")?.Split('\u001f', StringSplitOptions.RemoveEmptyEntries)
                ?? (Environment.GetEnvironmentVariable("RUSTFLAGS") ?? "").Split(' ', StringSplitOptions.RemoveEmptyEntries);
            environment["CARGO_ENCODED_RUSTFLAGS"] = string.Join('\u001f', inheritedFlags.Concat(platform.RustFlags));
            var arguments = $"build --locked --release --bin zzu --target {Platform}";
            var tool = platform.Builder == BuildBackend.Cross ? ToolResolver.GetPathTool("cross") : Cargo;
            tool(arguments, workingDirectory: RootDirectory, environmentVariables: environment, logger: LogToolOutput);
        });

    Target Package => target => target
        .DependsOn(Compile)
        .Produces(DistDirectory / "*.tar.gz*", DistDirectory / "*.zip*")
        .Executes(() =>
        {
            _ = GetPlatform(Platform);
            if (Directory.Exists(PackageDirectory))
                Directory.Delete(PackageDirectory, recursive: true);
            Directory.CreateDirectory(PackageDirectory);

            var isWindowsTarget = Platform.Contains("-windows-", StringComparison.Ordinal);
            var binaryName = isWindowsTarget ? "zzu.exe" : "zzu";
            var binary = PackageDirectory / binaryName;
            File.Copy(BuildDirectory / binaryName, binary);
            if (!OperatingSystem.IsWindows() && !isWindowsTarget)
                File.SetUnixFileMode(binary,
                    UnixFileMode.UserRead | UnixFileMode.UserWrite | UnixFileMode.UserExecute |
                    UnixFileMode.GroupRead | UnixFileMode.GroupExecute |
                    UnixFileMode.OtherRead | UnixFileMode.OtherExecute);

            File.Copy(RootDirectory / "LICENSE", PackageDirectory / "LICENSE");
            CreateArchive(PackageDirectory, isWindowsTarget);
        });

    static void CreateArchive(AbsolutePath directory, bool isWindowsTarget)
    {
        var archivePath = isWindowsTarget ? $"{directory}.zip" : $"{directory}.tar.gz";
        if (isWindowsTarget)
        {
            File.Delete(archivePath);
            ZipFile.CreateFromDirectory(directory, archivePath, CompressionLevel.SmallestSize, includeBaseDirectory: false);
        }
        else
        {
            using var file = File.Create(archivePath);
            using var gzip = new GZipStream(file, CompressionLevel.SmallestSize);
            TarFile.CreateFromDirectory(directory, gzip, includeBaseDirectory: false);
        }

        using var archive = File.OpenRead(archivePath);
        var checksum = Convert.ToHexStringLower(SHA256.HashData(archive));
        var filename = Path.GetFileName(archivePath);
        File.WriteAllText($"{archivePath}.sha256", $"{checksum}  {filename}\n");
        Log.Information("Package: {Archive}", archivePath);
        SetGitHubOutput("archive", directory.Name);
        SetGitHubOutput("archive_file", filename);
    }

    static void LogToolOutput(OutputType _, string output) => Log.Information("{Output}", output);

    static void SetGitHubOutput(string name, string value)
    {
        if (Environment.GetEnvironmentVariable("GITHUB_OUTPUT") is { } output)
            File.AppendAllText(output, $"{name}={value}{Environment.NewLine}");
    }
}
