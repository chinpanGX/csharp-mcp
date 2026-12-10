#if UNITY_EDITOR
using UnityEditor;
using UnityEngine;

namespace Probe.Gameplay
{
    // UNITY_EDITOR のときだけ存在する partial
    public partial class Player
    {
        private void DebugDraw()
        {
            Debug.DrawRay(transform.position, transform.forward);
        }

        private bool IsSelected => Selection.activeGameObject == gameObject;
    }
}
#else
namespace Probe.Gameplay
{
    public partial class Player
    {
        public const string PlayerBuildOnly = "player";
    }
}
#endif
