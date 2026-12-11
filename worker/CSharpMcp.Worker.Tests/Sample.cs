namespace CSharpMcp.Worker.Tests;

/// <summary>2 つのプロジェクト（Game.Core と Assembly-CSharp）からなる、テスト用の Unity プロジェクト。</summary>
static class Sample
{
    public const string HealthPath = "Assets/Core/Health.cs";
    public const string PlayerPath = "Assets/Player.cs";

    public const string Health = """
        namespace Game.Core
        {
            public interface IDamageable
            {
                void TakeDamage(int amount);
            }

            public class Health : IDamageable
            {
                public int Current;

                public void TakeDamage(int amount)
                {
                    Current -= amount;
                }
            }
        }
        """;

    public const string Player = """
        using Game.Core;
        using UnityEngine;

        public class Player : MonoBehaviour
        {
            [SerializeField] private int speed;
            public Health health;
            private int frames;

        #if UNITY_EDITOR
            public static bool EditorOnly;
        #endif

            void Update()
            {
                frames++;
                health.TakeDamage(speed);
                var hp = health.Current;
                EditorOnly = hp > 0;
            }
        }
        """;

    public static FakeUnityProject Create()
    {
        var p = new FakeUnityProject();
        p.Write(HealthPath, Health);
        p.Write(PlayerPath, Player);
        p.Csproj("Game.Core", [HealthPath]);
        p.Csproj("Assembly-CSharp", [PlayerPath], projectReferences: ["Game.Core"]);
        return p;
    }
}
