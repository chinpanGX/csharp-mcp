using Probe.Core;
using UnityEngine;

namespace Probe.Gameplay
{
    [CreateAssetMenu(menuName = "Probe/Potion")]
    public class Potion : ScriptableObject, IItem
    {
        [SerializeField] private int _id;
        public int Id => _id;
    }
}
