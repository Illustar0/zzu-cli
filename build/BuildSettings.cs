using System.Text.Json.Serialization;

sealed record BuildSettings(PlatformDefinition[] Platforms);

[JsonConverter(typeof(JsonStringEnumConverter<BuildBackend>))]
enum BuildBackend
{
    Cargo,
    Cross
}

sealed record PlatformDefinition
{
    public required string Target { get; init; }
    public required string NpmPackage { get; init; }
    public required string NpmOs { get; init; }
    public required string NpmCpu { get; init; }
    public string? NpmLibc { get; init; }
    public required string Runner { get; init; }
    public required BuildBackend Builder { get; init; }
    public Dictionary<string, string> Environment { get; init; } = [];
    [JsonPropertyName("rustflags")]
    public string[] RustFlags { get; init; } = [];
}
