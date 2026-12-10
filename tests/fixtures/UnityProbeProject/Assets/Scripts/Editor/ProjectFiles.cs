using UnityEditor;
using UnityEngine;

namespace Probe.Editor
{
    // -executeMethod Probe.Editor.ProjectFiles.Sync で csproj と sln を作り直す
    public static class ProjectFiles
    {
        public static void Sync()
        {
            AssetDatabase.Refresh();
            var editor = Unity.CodeEditor.CodeEditor.CurrentEditor;
            Debug.Log($"ProbeSync editor={editor.GetType().FullName} path={Unity.CodeEditor.CodeEditor.CurrentEditorInstallation}");
            editor.SyncAll();
        }
    }
}
