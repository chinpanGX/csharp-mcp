using Probe.Gameplay;
using UnityEditor;
using UnityEngine;

namespace Probe.Editor
{
    [CustomEditor(typeof(Player))]
    public class PlayerEditor : UnityEditor.Editor
    {
        public override void OnInspectorGUI()
        {
            DrawDefaultInspector();
            if (GUILayout.Button("Move"))
            {
                ((Player)target).Move(1f);
            }
        }
    }
}
