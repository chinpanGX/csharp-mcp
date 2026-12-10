using System.IO;
using UnityEditor;
using UnityEngine;

namespace Probe.Editor
{
    // -executeMethod Probe.Editor.ProjectFiles.Sync で csproj と slnx を作り直す
    public static class ProjectFiles
    {
        public static void Sync()
        {
            // 古い csproj が残っていると、生成の失敗に気づけない
            foreach (var old in Directory.GetFiles(".", "*.csproj"))
            {
                File.Delete(old);
            }

            AssetDatabase.Refresh();
            var editor = Unity.CodeEditor.CodeEditor.CurrentEditor;
            Debug.Log($"ProbeSync editor={editor.GetType().FullName} path={Unity.CodeEditor.CodeEditor.CurrentEditorInstallation}");
            editor.SyncAll();

            // 外部エディターが未設定だと SyncAll は何もせず戻る
            if (!File.Exists("Probe.Core.csproj"))
            {
                throw new FileNotFoundException("csproj was not generated. Set an external script editor in Unity Preferences > External Tools.");
            }
        }
    }
}
