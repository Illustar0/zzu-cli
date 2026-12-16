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

    [Parameter("Comma-separated Rust targets for Matrix and StageNpm; empty selects all")]
    readonly string Platforms = "";

    [Parameter("Package version for staged npm packages")]
    readonly string NpmVersion = "";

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

    PlatformDefinition[] SelectedPlatforms => string.IsNullOrWhiteSpace(Platforms)
        ? Settings.Platforms
        : Platforms.Split(',', StringSplitOptions.TrimEntries).Distinct().Select(GetPlatform).ToArray();

    AbsolutePath DistDirectory => RootDirectory / "dist";
    AbsolutePath NpmDirectory => DistDirectory / "npm";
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
            var matrix = JsonSerializer.Serialize(new
            {
                include = SelectedPlatforms.Select(platform => new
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
            if (!isWindowsTarget)
                MakeExecutable(binary);

            File.Copy(RootDirectory / "LICENSE", PackageDirectory / "LICENSE");
            CreateArchive(PackageDirectory, isWindowsTarget);
        });

    Target StageNpm => target => target
        .Requires(() => NpmVersion)
        .Produces(NpmDirectory)
        .Executes(() =>
        {
            ArgumentException.ThrowIfNullOrWhiteSpace(NpmVersion);
            var platforms = SelectedPlatforms;
            if (Directory.Exists(NpmDirectory))
                Directory.Delete(NpmDirectory, recursive: true);
            Directory.CreateDirectory(NpmDirectory);

            var order = new List<string>();
            foreach (var platform in platforms)
            {
                var directory = NpmDirectory / platform.NpmPackage.Split('/')[1];
                StagePlatformPackage(directory, platform);
                order.Add(directory.Name);
            }

            StageLauncherPackage(NpmDirectory / "zzu");
            order.Add("zzu");
            File.WriteAllLines(NpmDirectory / "publish-order.txt", order);
        });

    void StagePlatformPackage(AbsolutePath directory, PlatformDefinition platform)
    {
        var isWindows = platform.NpmOs == "win32";
        var extension = isWindows ? "zip" : "tar.gz";
        var archive = DistDirectory / $"zzu-{platform.Target}.{extension}";
        if (!File.Exists(archive))
            throw new FileNotFoundException($"Missing archive for {platform.NpmPackage}: {archive}", archive);

        Directory.CreateDirectory(directory / "bin");
        var binary = directory / "bin" / (isWindows ? "zzu.exe" : "zzu");
        if (isWindows)
        {
            using var zip = ZipFile.OpenRead(archive);
            var entry = zip.GetEntry(binary.Name) ?? throw new InvalidDataException($"Missing {binary.Name} in {archive}");
            entry.ExtractToFile(binary);
        }
        else
        {
            using var file = File.OpenRead(archive);
            using var gzip = new GZipStream(file, CompressionMode.Decompress);
            using var tar = new TarReader(gzip);
            while (tar.GetNextEntry() is { } entry)
            {
                if (entry.Name is not ("zzu" or "./zzu"))
                    continue;
                entry.ExtractToFile(binary, overwrite: false);
                break;
            }
            if (!File.Exists(binary))
                throw new InvalidDataException($"Missing {binary.Name} in {archive}");
            MakeExecutable(binary);
        }

        var manifest = NpmManifest(platform.NpmPackage, $"Prebuilt {platform.Target} binary for @illustar0/zzu");
        manifest["os"] = new[] { platform.NpmOs };
        manifest["cpu"] = new[] { platform.NpmCpu };
        if (!string.IsNullOrWhiteSpace(platform.NpmLibc))
            manifest["libc"] = new[] { platform.NpmLibc };
        manifest["files"] = new[] { "bin" };
        manifest["preferUnplugged"] = true;
        WriteNpmPackage(directory, manifest);
    }

    void StageLauncherPackage(AbsolutePath directory)
    {
        Directory.CreateDirectory(directory / "bin");
        Directory.CreateDirectory(directory / "lib");
        var launcher = directory / "bin/zzu";
        File.Copy(RootDirectory / "build/npm/zzu", launcher);
        MakeExecutable(launcher);
        File.Copy(RootDirectory / "build/npm/resolve.cjs", directory / "lib/resolve.cjs");
        File.Copy(RootDirectory / "build/npm/install.cjs", directory / "install.cjs");
        File.Copy(RootDirectory / "README.md", directory / "README.md");
        Directory.CreateDirectory(directory / "skills/zzu-cli");
        File.Copy(RootDirectory / "skills/zzu-cli/SKILL.md", directory / "skills/zzu-cli/SKILL.md");

        var manifest = NpmManifest("@illustar0/zzu", "Dual-mode (AI Agent & Human) CLI for Zhengzhou University campus services");
        manifest["type"] = "commonjs";
        manifest["keywords"] = new[] { "cli", "zzu", "campus", "agent" };
        manifest["bin"] = new { zzu = "bin/zzu" };
        manifest["scripts"] = new { postinstall = "node install.cjs" };
        manifest["files"] = new[] { "bin", "lib", "install.cjs", "skills" };
        manifest["engines"] = new { node = ">=18" };
        manifest["optionalDependencies"] = Settings.Platforms.ToDictionary(platform => platform.NpmPackage, _ => NpmVersion);
        WriteNpmPackage(directory, manifest);
    }

    Dictionary<string, object> NpmManifest(string name, string description) => new()
    {
        ["name"] = name,
        ["version"] = NpmVersion,
        ["description"] = description,
        ["license"] = "GPL-3.0-or-later",
        ["author"] = "Illustar0",
        ["repository"] = new { type = "git", url = "git+https://github.com/Illustar0/zzu-cli.git" },
        ["bugs"] = new { url = "https://github.com/Illustar0/zzu-cli/issues" },
        ["homepage"] = "https://github.com/Illustar0/zzu-cli#readme"
    };

    static readonly JsonSerializerOptions NpmJsonOptions = new()
    {
        WriteIndented = true
    };

    static void WriteNpmPackage(AbsolutePath directory, Dictionary<string, object> manifest)
    {
        File.Copy(RootDirectory / "LICENSE", directory / "LICENSE");
        File.WriteAllText(directory / "package.json", JsonSerializer.Serialize(manifest, NpmJsonOptions) + "\n");
    }

    static void MakeExecutable(AbsolutePath binary)
    {
        if (!OperatingSystem.IsWindows())
            File.SetUnixFileMode(binary,
                UnixFileMode.UserRead | UnixFileMode.UserWrite | UnixFileMode.UserExecute |
                UnixFileMode.GroupRead | UnixFileMode.GroupExecute |
                UnixFileMode.OtherRead | UnixFileMode.OtherExecute);
    }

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
