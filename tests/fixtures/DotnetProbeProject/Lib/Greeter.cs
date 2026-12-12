namespace Lib;

public class Greeter
{
#if NET10_0_OR_GREATER && FROM_PROPS
    public string Hello() => string.Join(",", new List<string> { "ten" });
#else
    public string Hello() => "old";
#endif
}
