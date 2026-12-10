using System.Collections.Generic;

namespace Probe.Core
{
    // ネスト型とオーバーロード
    public class Inventory
    {
        public enum SlotKind { Weapon, Item }

        public class Slot
        {
            public SlotKind Kind;
            public int Count;

            public struct Key
            {
                public int Id;
            }
        }

        private readonly Dictionary<Slot.Key, Slot> _slots = new Dictionary<Slot.Key, Slot>();

        public void Add(int id) => Add(id, 1);

        public void Add(int id, int count) => Add(id, count, SlotKind.Item);

        public void Add(int id, int count, SlotKind kind)
        {
            var key = new Slot.Key { Id = id };
            if (_slots.TryGetValue(key, out var slot))
            {
                slot.Count += count;
                return;
            }
            _slots[key] = new Slot { Kind = kind, Count = count };
        }

        public void Add(string name) => Add(name.GetHashCode());

        public void Add<T>(T value) where T : IItem => Add(value.Id);
    }
}
