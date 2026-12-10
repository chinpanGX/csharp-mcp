using UnityEngine;

namespace Probe.Gameplay
{
    // partial class の 2 つ目
    public partial class Player
    {
        public void Move(float distance) => Move(Vector3.forward, distance);

        public void Move(Vector3 direction, float distance)
        {
            if (_target != null)
            {
                direction = (_target.position - transform.position).normalized;
            }
            transform.position += direction * distance;
        }
    }
}
