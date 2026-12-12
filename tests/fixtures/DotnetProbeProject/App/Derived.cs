namespace App;

public class Derived : Lib.Base
{
    public override void Run() { }

    void Call() => Run();
}
