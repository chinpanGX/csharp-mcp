using System.Text.RegularExpressions;

namespace App;

// ソースジェネレーター(GeneratedRegex)が、下の partial メソッドの実装を生成する。生成されたコードは結果に出さない
public static partial class Patterns
{
    [GeneratedRegex("a+")]
    public static partial Regex Letters();

    public static bool Use(string s) => Letters().IsMatch(s);
}
