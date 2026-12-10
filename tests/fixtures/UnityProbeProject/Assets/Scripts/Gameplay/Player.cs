using Probe.Core;
using UnityEngine;

namespace Probe.Gameplay
{
    // partial class の 1 つ目（MonoBehaviour と SerializeField）
    public partial class Player : MonoBehaviour
    {
        [SerializeField] private int _hp = 100;
        [SerializeField] private Transform _target;
        [SerializeField, Range(0f, 10f)] private float _speed = 3f;

        private readonly Inventory _inventory = new Inventory();

        private void Start()
        {
            _inventory.Add(1);
            _inventory.Add("potion");
            _inventory.Add(2, 5, Inventory.SlotKind.Weapon);
        }

        private void Update()
        {
            Move(_speed * Time.deltaTime);
#if UNITY_EDITOR
            DebugDraw();
#endif
        }
    }
}
