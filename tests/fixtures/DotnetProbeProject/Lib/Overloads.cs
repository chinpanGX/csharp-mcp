namespace Lib;

// 同じ呼び出しが、ターゲットごとに別のオーバーロードになる
public static class Overloads
{
#if NET10_0_OR_GREATER
    public static void Take(long x) { }
#else
    public static void Take(int x) { }
#endif

    public static void Use() => Take(1);
}
