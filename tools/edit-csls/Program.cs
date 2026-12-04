// The C# language helper of the editor: Classifies C# source code the way Visual Studio does.
//
// It's started once and then serves requests on stdin until that is closed. The protocol is
// line based, with raw payloads following the request line:
//
//   -> classify <key> <version> <path bytes> <text bytes>\n<path><text>
//   <- status <text>\n                              (any number of times, at any time)
//   <- failed <key> <version>\n                  (instead of a result, if we couldn't tell)
//   <- result <key> <version> <span count>\n
//      <line> <start> <end> <kind>\n                (span count times)
//   <- diagnostics <key> <version> <count>\n        (always follows a result)
//      <line> <start> <end> <severity> <message>\n  (count times)
//
// `key` and `version` are opaque to us and echoed back. `path` may be empty. Both `path` and
// `text` are UTF-8. Spans are sorted, don't overlap, never cross lines, and `start` and `end`
// are UTF-8 byte offsets into their line. `kind` is one of the `Kind` values below.
//
// Diagnostics are the errors (severity 2) and warnings (severity 1) of the compiler. They
// may overlap and those that span multiple lines are reported once per line. They're sent
// separately, because they take longer to compute and the colors shouldn't have to wait.
// Files that don't belong to a project get none: Almost all of them would be bogus.
//
// The first request for a file loads the project it belongs to, which can take a while.
// Requests are handled one at a time, in order.

using System.Collections.Immutable;
using System.Text;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.Classification;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.MSBuild;
using Microsoft.CodeAnalysis.Text;

var utf8 = new UTF8Encoding(encoderShouldEmitUTF8Identifier: false);
using var stdin = Console.OpenStandardInput();
using var stdout = new BufferedStream(Console.OpenStandardOutput(), 1 << 16);
var projects = new Projects(Status);

while (ReadLine(stdin) is { } line)
{
    var parts = line.Split(' ');
    if (parts.Length != 5 || parts[0] != "classify")
    {
        // We can't know how much payload follows, so there's no way to recover from this.
        Console.Error.WriteLine($"edit-csls: malformed request: {line}");
        return 2;
    }

    var key = parts[1];
    var version = parts[2];
    var path = utf8.GetString(ReadExactly(stdin, int.Parse(parts[3])));
    var text = utf8.GetString(ReadExactly(stdin, int.Parse(parts[4])));

    Document document;
    List<Span> spans;
    try
    {
        document = projects.GetDocument(path, text);
        spans = Classify(document, text);
    }
    catch (Exception e)
    {
        // An empty result would mean "nothing in this file is highlighted".
        Status($"C#: {e.Message}");
        Write($"failed {key} {version}\n");
        continue;
    }

    var output = new StringBuilder();
    output.Append($"result {key} {version} {spans.Count}\n");
    foreach (var s in spans)
    {
        output.Append($"{s.Line} {s.Start} {s.End} {(int)s.Kind}\n");
    }
    Write(output.ToString());

    List<Problem> problems;
    try
    {
        problems = projects.IsLoose(document) ? [] : Diagnose(document, text);
    }
    catch (Exception e)
    {
        Status($"C#: {e.Message}");
        problems = [];
    }

    output.Clear();
    output.Append($"diagnostics {key} {version} {problems.Count}\n");
    foreach (var p in problems)
    {
        output.Append($"{p.Line} {p.Start} {p.End} {p.Severity} {p.Message.ReplaceLineEndings(" ")}\n");
    }
    Write(output.ToString());
}

return 0;

void Status(string text)
{
    Write($"status {text.ReplaceLineEndings(" ")}\n");
}

void Write(string text)
{
    stdout.Write(utf8.GetBytes(text));
    stdout.Flush();
}

static string? ReadLine(Stream stream)
{
    var bytes = new List<byte>();
    while (true)
    {
        var b = stream.ReadByte();
        if (b < 0)
        {
            return null;
        }
        if (b == '\n')
        {
            return Encoding.UTF8.GetString(bytes.ToArray());
        }
        bytes.Add((byte)b);
    }
}

static byte[] ReadExactly(Stream stream, int count)
{
    var buffer = new byte[count];
    stream.ReadExactly(buffer);
    return buffer;
}

static List<Span> Classify(Document document, string text)
{
    var source = document.GetTextAsync().GetAwaiter().GetResult();
    var classified = Classifier
        .GetClassifiedSpansAsync(document, new TextSpan(0, source.Length))
        .GetAwaiter()
        .GetResult();

    // Roslyn reports some ranges multiple times: Once for what the token is, and again for
    // "additive" traits such as being static. We want exactly one kind per range and so we
    // drop the additive ones, and let later (= semantic) classifications win over earlier ones.
    var ranges = new List<(TextSpan Span, Kind Kind)>();
    foreach (var c in classified.OrderBy(c => c.TextSpan.Start).ThenBy(c => c.TextSpan.End))
    {
        if (ClassificationTypeNames.AdditiveTypeNames.Contains(c.ClassificationType))
        {
            continue;
        }

        var kind = Kinds.FromClassification(c.ClassificationType);
        if (ranges.Count > 0 && ranges[^1].Span == c.TextSpan)
        {
            if (kind != Kind.None)
            {
                ranges[^1] = (c.TextSpan, kind);
            }
        }
        else if (ranges.Count == 0 || c.TextSpan.Start >= ranges[^1].Span.End)
        {
            ranges.Add((c.TextSpan, kind));
        }
    }

    // Now split the ranges into lines and translate UTF-16 offsets to UTF-8 ones.
    var spans = new List<Span>();
    foreach (var (span, kind) in ranges)
    {
        if (kind == Kind.None || span.IsEmpty)
        {
            continue;
        }

        var first = source.Lines.GetLineFromPosition(span.Start).LineNumber;
        var last = source.Lines.GetLineFromPosition(span.End).LineNumber;
        for (var y = first; y <= last; y++)
        {
            var line = source.Lines[y];
            var beg = Math.Max(span.Start, line.Start);
            var end = Math.Min(span.End, line.End);
            if (beg < end)
            {
                var prefix = Encoding.UTF8.GetByteCount(text.AsSpan(line.Start, beg - line.Start));
                var length = Encoding.UTF8.GetByteCount(text.AsSpan(beg, end - beg));
                spans.Add(new Span(y, prefix, prefix + length, kind));
            }
        }
    }
    return spans;
}

static List<Problem> Diagnose(Document document, string text)
{
    var source = document.GetTextAsync().GetAwaiter().GetResult();
    var model = document.GetSemanticModelAsync().GetAwaiter().GetResult();
    var problems = new List<Problem>();
    if (model is null)
    {
        return problems;
    }

    foreach (var d in model.GetDiagnostics())
    {
        if (d.IsSuppressed || d.Severity < DiagnosticSeverity.Warning || !d.Location.IsInSource)
        {
            continue;
        }

        var severity = d.Severity == DiagnosticSeverity.Error ? 2 : 1;
        var message = $"{d.Id}: {d.GetMessage()}";
        var span = d.Location.SourceSpan;

        var first = source.Lines.GetLineFromPosition(span.Start).LineNumber;
        var last = source.Lines.GetLineFromPosition(span.End).LineNumber;
        for (var y = first; y <= last; y++)
        {
            var line = source.Lines[y];
            var beg = Math.Max(span.Start, line.Start);
            var end = Math.Min(span.End, line.End);

            // Something that's missing has no extent, e.g. a `;`. Mark the character at that
            // position then, or the one before it if that's where the line ends.
            if (beg >= end)
            {
                if (y != first || line.Start == line.End)
                {
                    continue;
                }
                beg = Math.Min(beg, line.End - 1);
                end = beg + 1;
                // Don't split surrogate pairs.
                if (char.IsLowSurrogate(text[beg]) && beg > line.Start)
                {
                    beg--;
                }
                if (end < line.End && char.IsHighSurrogate(text[end - 1]))
                {
                    end++;
                }
            }

            var prefix = Encoding.UTF8.GetByteCount(text.AsSpan(line.Start, beg - line.Start));
            var length = Encoding.UTF8.GetByteCount(text.AsSpan(beg, end - beg));
            problems.Add(new Problem(y, prefix, prefix + length, severity, message));
        }
    }

    problems.Sort((a, b) => a.Line != b.Line ? a.Line.CompareTo(b.Line) : a.Start.CompareTo(b.Start));
    return problems;
}

readonly record struct Span(int Line, int Start, int End, Kind Kind);

readonly record struct Problem(int Line, int Start, int End, int Severity, string Message);

// NOTE: These values are part of the protocol. The editor has the same list.
enum Kind
{
    None = 0,
    Keyword = 1,
    KeywordControl = 2,
    Comment = 3,
    String = 4,
    StringEscape = 5,
    Number = 6,
    Operator = 7,
    Class = 8,
    Struct = 9,
    Interface = 10,
    Enum = 11,
    Delegate = 12,
    TypeParameter = 13,
    Method = 14,
    Local = 15,
    Parameter = 16,
    Preprocessor = 17,
    ExcludedCode = 18,
    DocComment = 19,
    DocCommentTag = 20,
    DocCommentAttribute = 21,
    Label = 22,
}

static class Kinds
{
    public static Kind FromClassification(string type) => type switch
    {
        ClassificationTypeNames.Keyword => Kind.Keyword,
        ClassificationTypeNames.ControlKeyword => Kind.KeywordControl,
        ClassificationTypeNames.Comment => Kind.Comment,
        ClassificationTypeNames.StringLiteral => Kind.String,
        ClassificationTypeNames.VerbatimStringLiteral => Kind.String,
        ClassificationTypeNames.StringEscapeCharacter => Kind.StringEscape,
        ClassificationTypeNames.NumericLiteral => Kind.Number,
        ClassificationTypeNames.Operator => Kind.Operator,
        ClassificationTypeNames.OperatorOverloaded => Kind.Method,
        ClassificationTypeNames.ClassName => Kind.Class,
        ClassificationTypeNames.RecordClassName => Kind.Class,
        ClassificationTypeNames.StructName => Kind.Struct,
        ClassificationTypeNames.RecordStructName => Kind.Struct,
        ClassificationTypeNames.InterfaceName => Kind.Interface,
        ClassificationTypeNames.EnumName => Kind.Enum,
        ClassificationTypeNames.DelegateName => Kind.Delegate,
        ClassificationTypeNames.TypeParameterName => Kind.TypeParameter,
        ClassificationTypeNames.MethodName => Kind.Method,
        ClassificationTypeNames.ExtensionMethodName => Kind.Method,
        ClassificationTypeNames.LocalName => Kind.Local,
        ClassificationTypeNames.ParameterName => Kind.Parameter,
        ClassificationTypeNames.PreprocessorKeyword => Kind.Preprocessor,
        ClassificationTypeNames.ExcludedCode => Kind.ExcludedCode,
        ClassificationTypeNames.LabelName => Kind.Label,
        ClassificationTypeNames.XmlDocCommentText => Kind.DocComment,
        ClassificationTypeNames.XmlDocCommentComment => Kind.DocComment,
        ClassificationTypeNames.XmlDocCommentDelimiter => Kind.DocCommentTag,
        ClassificationTypeNames.XmlDocCommentName => Kind.DocCommentTag,
        ClassificationTypeNames.XmlDocCommentEntityReference => Kind.DocCommentTag,
        ClassificationTypeNames.XmlDocCommentProcessingInstruction => Kind.DocCommentTag,
        ClassificationTypeNames.XmlDocCommentCDataSection => Kind.DocCommentTag,
        ClassificationTypeNames.XmlDocCommentAttributeName => Kind.DocCommentAttribute,
        ClassificationTypeNames.XmlDocCommentAttributeQuotes => Kind.DocCommentAttribute,
        ClassificationTypeNames.XmlDocCommentAttributeValue => Kind.DocCommentAttribute,
        // Everything else is drawn as plain text: identifiers we know nothing about, fields,
        // properties, events, enum members, constants, namespaces, punctuation, etc.
        _ => Kind.None,
    };
}

/// Keeps the projects that were loaded so far, and the current text of their documents.
sealed class Projects(Action<string> status)
{
    private MSBuildWorkspace? _workspace;
    private Solution? _solution;
    // Project files we tried to load, successfully or not, so that we only try once.
    private readonly HashSet<string> _loaded = new(StringComparer.OrdinalIgnoreCase);
    // Files that don't belong to any project we know live in here.
    private AdhocWorkspace? _looseWorkspace;
    private Solution? _looseSolution;
    private ProjectId? _looseProject;

    /// Whether the document belongs to no project, and so knows nothing but itself.
    public bool IsLoose(Document document) => document.Project.Id == _looseProject;

    public Document GetDocument(string path, string text)
    {
        var source = SourceText.From(text);

        if (path.Length > 0)
        {
            path = Path.GetFullPath(path);

            if (FindProjectFile(path) is { } projectFile && _loaded.Add(projectFile))
            {
                LoadProject(projectFile);
            }

            if (_solution is not null)
            {
                var id = _solution.GetDocumentIdsWithFilePath(path).FirstOrDefault();
                if (id is not null)
                {
                    _solution = _solution.WithDocumentText(id, source);
                    return _solution.GetDocument(id)!;
                }

                // A file that isn't part of the project (yet), e.g. because it's new. Pretend
                // that it is, so that it sees everything else in the project next to it.
                var owner = _solution.Projects
                    .Where(p => p.FilePath is not null && IsInDirectoryOf(path, p.FilePath))
                    .OrderByDescending(p => p.FilePath!.Length)
                    .FirstOrDefault();
                if (owner is not null)
                {
                    var document = owner.AddDocument(Path.GetFileName(path), source, filePath: path);
                    _solution = document.Project.Solution;
                    return document;
                }
            }
        }

        return GetLooseDocument(path, source);
    }

    private void LoadProject(string projectFile)
    {
        var name = Path.GetFileName(projectFile);
        status($"C#: loading {name}…");

        try
        {
            if (_workspace is null)
            {
                _workspace = MSBuildWorkspace.Create();
                _workspace.SkipUnrecognizedProjects = true;
            }

            // Projects referenced by this one are loaded along with it.
            var project = _workspace.OpenProjectAsync(projectFile).GetAwaiter().GetResult();
            _solution = project.Solution;

            foreach (var p in _solution.Projects)
            {
                if (p.FilePath is not null)
                {
                    _loaded.Add(p.FilePath);
                }
            }

            var failure = _workspace.Diagnostics.FirstOrDefault(d => d.Kind == WorkspaceDiagnosticKind.Failure);
            status(failure is null || project.MetadataReferences.Count > 0 ? "" : $"C#: {name}: {failure.Message}");
        }
        catch (Exception e)
        {
            status($"C#: {name}: {e.Message}");
        }
    }

    // Files without a project only get to know the .NET base class library.
    private Document GetLooseDocument(string path, SourceText source)
    {
        if (_looseSolution is null)
        {
            _looseWorkspace = new AdhocWorkspace();

            var references = ((string?)AppContext.GetData("TRUSTED_PLATFORM_ASSEMBLIES") ?? "")
                .Split(Path.PathSeparator, StringSplitOptions.RemoveEmptyEntries)
                .Select(p => (MetadataReference)MetadataReference.CreateFromFile(p));

            var project = _looseWorkspace.AddProject(
                ProjectInfo.Create(
                    ProjectId.CreateNewId(),
                    VersionStamp.Create(),
                    name: "loose",
                    assemblyName: "loose",
                    language: LanguageNames.CSharp,
                    parseOptions: new CSharpParseOptions(LanguageVersion.Preview),
                    compilationOptions: new CSharpCompilationOptions(OutputKind.DynamicallyLinkedLibrary),
                    metadataReferences: references));
            _looseProject = project.Id;
            _looseSolution = project.Solution;
        }

        var name = path.Length > 0 ? path : "untitled.cs";
        var id = _looseSolution.GetDocumentIdsWithFilePath(name).FirstOrDefault();
        if (id is null)
        {
            var document = _looseSolution.GetProject(_looseProject!)!.AddDocument(Path.GetFileName(name), source, filePath: name);
            _looseSolution = document.Project.Solution;
            return document;
        }

        _looseSolution = _looseSolution.WithDocumentText(id, source);
        return _looseSolution.GetDocument(id)!;
    }

    // The closest project file in the directory of `path` or any of its parents.
    private static string? FindProjectFile(string path)
    {
        for (var dir = Path.GetDirectoryName(path); !string.IsNullOrEmpty(dir); dir = Path.GetDirectoryName(dir))
        {
            try
            {
                var project = Directory.EnumerateFiles(dir, "*.csproj").Order(StringComparer.OrdinalIgnoreCase).FirstOrDefault();
                if (project is not null)
                {
                    return project;
                }
            }
            catch (Exception e) when (e is IOException or UnauthorizedAccessException)
            {
                return null;
            }
        }
        return null;
    }

    private static bool IsInDirectoryOf(string path, string projectFile)
    {
        var dir = Path.GetDirectoryName(projectFile) + Path.DirectorySeparatorChar;
        return path.StartsWith(dir, StringComparison.OrdinalIgnoreCase);
    }
}
