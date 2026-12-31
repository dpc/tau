use super::*;

/// Independent entry and encoded-byte caps must evict even with shared consumer
/// Arcs; cache eviction never invalidates a request's already verified bytes.
#[test]
fn cache_enforces_entry_and_byte_limits_without_revoking_consumers() {
    let key = |index: u64| -> BlobKey { format!("{index:024x}").parse().expect("key") };
    let mut cache = Cache::default();
    let entry_victim = Arc::from([1_u8]);
    for index in 0..MAX_CACHE_ENTRIES as u64 {
        let bytes = if index == 1 {
            Arc::clone(&entry_victim)
        } else {
            Arc::from([42_u8])
        };
        cache.insert(key(index), bytes);
    }
    let retained = cache.get(&key(0)).expect("resident");
    cache.insert(key(MAX_CACHE_ENTRIES as u64), Arc::from([43_u8]));
    assert!(cache.get(&key(1)).is_none(), "least recently used entry");
    assert_eq!(&*entry_victim, &[1]);
    assert!(cache.get(&key(0)).is_some(), "hit updates local recency");
    cache.clear();
    assert_eq!(&*retained, &[42]);
    let byte_victim = Arc::from(vec![0_u8; 8 * 1024 * 1024]);
    cache.insert(key(0), Arc::clone(&byte_victim));
    for index in 1..9 {
        cache.insert(key(index), vec![index as u8; 8 * 1024 * 1024].into());
    }
    assert!(cache.get(&key(0)).is_none());
    assert_eq!(byte_victim.len(), 8 * 1024 * 1024);
    assert!(byte_victim.iter().all(|&byte| byte == 0));
    assert_eq!(cache.bytes, MAX_CACHE_BYTES);
    assert_eq!(cache.entries.len(), 8);
}
