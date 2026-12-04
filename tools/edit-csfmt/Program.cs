// Formats C# source code the way Visual Studio's "Format Document" does.
//
// Usage: edit-csfmt [FILE] < input.cs > output.cs
//
// The source code is read from stdin and the formatted result is written to stdout.
// FILE is never read or written. It only tells where the code belongs, so that the
// .editorconfig files that apply to it are found. Without it, the defaults are used.
//
// Exit code 0 means stdout holds the formatted code. Otherwise stderr holds the reason.

using System.Text;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.Formatting;
using Microsoft.CodeAnalysis.Text;

try
{
    var utf8 = new UTF8Encoding(encoderShouldEmitUTF8Identifier: false);

    string input;
    using (var stdin = Console.OpenStandardInput())
    using (var reader = new StreamReader(stdin, utf8))
    {
        input = reader.ReadToEnd();
    }

    // Without a path Roslyn doesn't apply any .editorconfig, which is what we want then.
    var path = args.Length > 0 && args[0].Length > 0 ? Path.GetFullPath(args[0]) : null;
    var output = Format(input, path);

    using var stdout = Console.OpenStandardOutput();
    stdout.Write(utf8.GetBytes(output));
    return 0;
}
catch (Exception e)
{
    Console.Error.WriteLine(e.Message);
    return 1;
}

static string Format(string input, string? path)
{
    using var workspace = new AdhocWorkspace();

    var project = workspace.AddProject(
        ProjectInfo.Create(
            ProjectId.CreateNewId(),
            VersionStamp.Create(),
            name: "edit-csfmt",
            assemblyName: "edit-csfmt",
            language: LanguageNames.CSharp,
            // Formatting must not depend on which preprocessor symbols happen to be defined,
            // and the newest language version parses the widest range of code.
            parseOptions: new CSharpParseOptions(LanguageVersion.Preview)));

    if (path != null)
    {
        foreach (var config in FindEditorConfigs(path))
        {
            project = project
                .AddAnalyzerConfigDocument(
                    ".editorconfig",
                    SourceText.From(File.ReadAllText(config)),
                    filePath: config)
                .Project;
        }
    }

    var document = project.AddDocument(
        Path.GetFileName(path) ?? "input.cs",
        SourceText.From(input),
        filePath: path);

    var formatted = Formatter.FormatAsync(document).GetAwaiter().GetResult();
    var output = formatted.GetTextAsync().GetAwaiter().GetResult().ToString();

    return MatchNewlines(output, input);
}

// Returns the .editorconfig files that apply to `path`, innermost first.
static IEnumerable<string> FindEditorConfigs(string path)
{
    for (var dir = Path.GetDirectoryName(path); !string.IsNullOrEmpty(dir); dir = Path.GetDirectoryName(dir))
    {
        var config = Path.Combine(dir, ".editorconfig");
        if (File.Exists(config))
        {
            yield return config;
        }
    }
}

// The formatter writes new line breaks in the style of the platform (or of the .editorconfig).
// The editor that called us has its own idea of what line breaks the document uses however,
// so we stick to what we were given. This also makes "nothing changed" easy to detect.
static string MatchNewlines(string output, string input)
{
    var lf = input.IndexOf('\n');
    if (lf < 0)
    {
        return output;
    }

    var newline = lf > 0 && input[lf - 1] == '\r' ? "\r\n" : "\n";
    return output.ReplaceLineEndings(newline);
}
