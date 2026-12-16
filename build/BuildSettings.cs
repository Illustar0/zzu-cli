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
    public required string Runner { get; init; }
    public required BuildBackend Builder { get; init; }
    public Dictionary<string, string> Environment { get; init; } = [];
    [JsonPropertyName("rustflags")]
    public string[] RustFlags { get; init; } = [];
}
