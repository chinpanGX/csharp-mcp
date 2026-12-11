namespace CSharpMcp.Worker.Tests;

/// <summary>2 つのプロジェクト（Game.Core と Assembly-CSharp）からなる、テスト用の Unity プロジェクト。</summary>
static class Sample
{
    public const string HealthPath = "Assets/Core/Health.cs";
    public const string PlayerPath = "Assets/Player.cs";
    public const string EnemyPath = "Assets/Core/Enemy.cs";

    public const string Enemy = """
        namespace Game.Core
        {
            public class Enemy : IDamageable
            {
                public Enemy() {}

                public void TakeDamage(int amount) {}
            }
        }
        """;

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
            public Enemy enemy;
            private int frames;

        #if UNITY_EDITOR
            public static bool EditorOnly;
        #endif

            void Update()
            {
                frames++;
                health.TakeDamage(speed);
                enemy.TakeDamage(1);
                enemy = new Enemy();
                System.Action<int> hit = health.TakeDamage;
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
        p.Write(EnemyPath, Enemy);
        p.Csproj("Game.Core", [HealthPath, EnemyPath]);
        p.Csproj("Assembly-CSharp", [PlayerPath], projectReferences: ["Game.Core"]);
        return p;
    }
}
