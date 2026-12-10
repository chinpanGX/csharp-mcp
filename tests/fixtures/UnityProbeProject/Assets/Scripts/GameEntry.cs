using Probe.Gameplay;
using UnityEngine;

// asmdef の外（Assembly-CSharp）
public class GameEntry : MonoBehaviour
{
    [SerializeField] private Player _player;

    private void Start() => _player.Move(Vector3.up, 1f);
}
