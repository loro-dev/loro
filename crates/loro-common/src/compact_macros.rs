macro_rules! impl_entry_methods {
    ($($bound:tt)+) => {
        impl<'a, K: $($bound)+, V> Entry<'a, K, V> {
            #[inline]
            pub fn or_insert(self, default: V) -> &'a mut V {
                match self {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(default),
                }
            }
            #[inline]
            pub fn or_insert_with<F: FnOnce() -> V>(self, default: F) -> &'a mut V {
                match self {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(default()),
                }
            }
            #[inline]
            pub fn or_insert_with_key<F: FnOnce(&K) -> V>(self, default: F) -> &'a mut V {
                match self {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let value = default(entry.key());
                        entry.insert(value)
                    }
                }
            }
            #[inline]
            pub fn or_default(self) -> &'a mut V
            where
                V: Default,
            {
                match self {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(Default::default()),
                }
            }
            #[inline]
            pub fn and_modify<F: FnOnce(&mut V)>(mut self, f: F) -> Self {
                if let Entry::Occupied(ref mut entry) = self {
                    f(entry.get_mut());
                }
                self
            }
            #[inline]
            pub fn key(&self) -> &K {
                match self {
                    Entry::Occupied(entry) => entry.key(),
                    Entry::Vacant(entry) => entry.key(),
                }
            }
        }
    };
}

macro_rules! define_iter_adapter {
    (
        $(#[$meta:meta])?
        struct $name:ident<$($lt:lifetime,)? $($g:ident $(: $glt:lifetime)?),+>($inner:ty) -> $item:ty,
        map = $map:expr,
        clone = $clone:tt,
        double_ended = $de:tt,
        exact = $exact:tt
    ) => {
        pub struct $name<$($lt,)? $($g $(: $glt)?),+> {
            inner: $inner,
        }
        define_iter_adapter!(@clone $clone, $name<$($lt,)? $($g),+>);
        impl<$($lt,)? $($g),+> Iterator for $name<$($lt,)? $($g),+> {
            type Item = $item;
            #[inline]
            fn next(&mut self) -> Option<Self::Item> {
                #[allow(clippy::redundant_closure_call)]
                self.inner.next().map($map)
            }
            define_iter_adapter!(@size_hint $exact);
        }
        define_iter_adapter!(@double_ended $de, $name<$($lt,)? $($g),+>, $item, $map);
        define_iter_adapter!(@exact $exact, $name<$($lt,)? $($g),+>);
        impl<$($lt,)? $($g),+> FusedIterator for $name<$($lt,)? $($g),+> {}
    };
    (@borrowed_map $name:ident, $inner:ident, $item:ty, $map:expr, clone: $clone:tt, double_ended: $de:tt) => {
        define_iter_adapter!(struct $name<'a, K: 'a, V: 'a>($inner<'a, K, V>) -> $item, map = $map, clone = $clone, double_ended = $de, exact = true);
    };
    (@owned_map $name:ident, $inner:ident, $item:ty, $map:expr, double_ended: $de:tt) => {
        define_iter_adapter!(struct $name<K, V>($inner<K, V>) -> $item, map = $map, clone = false, double_ended = $de, exact = true);
    };
    (@borrowed_set $name:ident, $inner:ty, $item:ty, $map:expr, clone: $clone:tt, double_ended: $de:tt, exact: $exact:tt) => {
        define_iter_adapter!(struct $name<'a, T: 'a>($inner) -> $item, map = $map, clone = $clone, double_ended = $de, exact = $exact);
    };
    (@owned_set $name:ident, $inner:ty, double_ended: $de:tt) => {
        define_iter_adapter!(struct $name<T>($inner) -> T, map = |x| x, clone = false, double_ended = $de, exact = true);
    };
    (@clone true, $name:ident<$($lt:lifetime,)? $($g:ident),+>) => {
        impl<$($lt,)? $($g),+> Clone for $name<$($lt,)? $($g),+> {
            fn clone(&self) -> Self { Self { inner: self.inner.clone() } }
        }
    };
    (@clone false, $($rest:tt)*) => {};
    (@size_hint true) => {
        #[inline]
        fn size_hint(&self) -> (usize, Option<usize>) { self.inner.size_hint() }
    };
    (@size_hint false) => {};
    (@exact true, $name:ident<$($lt:lifetime,)? $($g:ident),+>) => {
        impl<$($lt,)? $($g),+> ExactSizeIterator for $name<$($lt,)? $($g),+> {}
    };
    (@exact false, $($rest:tt)*) => {};
    (@double_ended true, $name:ident<$($lt:lifetime,)? $($g:ident),+>, $item:ty, $map:expr) => {
        impl<$($lt,)? $($g),+> DoubleEndedIterator for $name<$($lt,)? $($g),+> {
            #[inline]
            fn next_back(&mut self) -> Option<Self::Item> {
                #[allow(clippy::redundant_closure_call)]
                self.inner.next_back().map($map)
            }
        }
    };
    (@double_ended false, $($rest:tt)*) => {};
}

macro_rules! impl_compact_serde_arbitrary {
    (@map $ty:ident, [$($bound:tt)+], $init:expr) => {
        impl<K: $($bound)+ + Serialize, V: Serialize> Serialize for $ty<K, V> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(self.len()))?;
                for (k, v) in self.iter() { map.serialize_entry(k, v)?; }
                map.end()
            }
        }
        impl<'de, K: $($bound)+ + Deserialize<'de>, V: Deserialize<'de>> Deserialize<'de> for $ty<K, V> {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct MapVisitor<K, V>(PhantomData<(K, V)>);
                impl<'de, K: $($bound)+ + Deserialize<'de>, V: Deserialize<'de>> Visitor<'de> for MapVisitor<K, V> {
                    type Value = $ty<K, V>;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("a map") }
                    fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                        #[allow(clippy::redundant_closure_call)]
                        let mut map = ($init)(access.size_hint());
                        while let Some((k, v)) = access.next_entry()? { map.insert(k, v); }
                        Ok(map)
                    }
                }
                deserializer.deserialize_map(MapVisitor(PhantomData))
            }
        }
        impl<'a, K: $($bound)+ + Arbitrary<'a>, V: Arbitrary<'a>> Arbitrary<'a> for $ty<K, V> {
            fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
                Ok(Vec::<(K, V)>::arbitrary(u)?.into_iter().collect())
            }
        }
    };
    (@set $ty:ident, [$($bound:tt)+], $init:expr) => {
        impl<T: $($bound)+ + Serialize> Serialize for $ty<T> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut seq = serializer.serialize_seq(Some(self.len()))?;
                for v in self.iter() { seq.serialize_element(v)?; }
                seq.end()
            }
        }
        impl<'de, T: $($bound)+ + Deserialize<'de>> Deserialize<'de> for $ty<T> {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct SetVisitor<T>(PhantomData<T>);
                impl<'de, T: $($bound)+ + Deserialize<'de>> Visitor<'de> for SetVisitor<T> {
                    type Value = $ty<T>;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("a set") }
                    fn visit_seq<A: SeqAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
                        #[allow(clippy::redundant_closure_call)]
                        let mut set = ($init)(access.size_hint());
                        while let Some(v) = access.next_element()? { set.insert(v); }
                        Ok(set)
                    }
                }
                deserializer.deserialize_seq(SetVisitor(PhantomData))
            }
        }
        impl<'a, T: $($bound)+ + Arbitrary<'a>> Arbitrary<'a> for $ty<T> {
            fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
                Ok(Vec::<T>::arbitrary(u)?.into_iter().collect())
            }
        }
    };
}
