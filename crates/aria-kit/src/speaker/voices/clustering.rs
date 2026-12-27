use crate::cancel::CancelToken;

/// Average-linkage clusters of unit vectors. Groups join while the average
/// cosine between them is at least `threshold`. Returns each vector's cluster,
/// numbered in the order the clusters first appear. `None` once `cancel`
/// fires.
///
/// Follows chains of nearest neighbors. Two groups that are nearest to each
/// other stay so whatever else joins, so the order of joins doesn't matter.
/// Takes O(n²) time and only the vectors' own space.
pub(super) fn cluster(
    voiceprints: &[&[f32]],
    threshold: f32,
    cancel: &CancelToken,
) -> Option<Vec<usize>> {
    let mut groups: Vec<Option<Group>> = voiceprints
        .iter()
        .map(|values| {
            Some(Group {
                sum: values.to_vec(),
                count: 1,
            })
        })
        .collect();
    let mut joined_into: Vec<usize> = (0..groups.len()).collect();
    let mut open: Vec<usize> = joined_into.clone();
    let mut chain: Vec<usize> = Vec::new();
    while open.len() > 1 {
        if cancel.is_cancelled() {
            return None;
        }
        let last = match chain.last() {
            Some(&last) => last,
            None => {
                chain.push(open[0]);
                open[0]
            }
        };
        let before = chain.len().checked_sub(2).map(|at| chain[at]);
        let (nearest, similarity) = nearest(&groups, &open, last, before);
        if similarity < threshold {
            // Nothing is near enough to it, now or after any other join.
            chain.pop();
            open.retain(|&group| group != last);
        } else if Some(nearest) == before {
            chain.truncate(chain.len() - 2);
            let (kept, taken) = (nearest.min(last), nearest.max(last));
            if let (Some(taken_group), Some(kept_group)) =
                (groups[taken].take(), groups[kept].as_mut())
            {
                kept_group.absorb(&taken_group);
            }
            joined_into[taken] = kept;
            open.retain(|&group| group != taken);
        } else {
            chain.push(nearest);
        }
    }
    Some(numbered(&joined_into))
}

struct Group {
    sum: Vec<f32>,
    count: usize,
}

impl Group {
    fn absorb(&mut self, other: &Self) {
        for (sum, value) in self.sum.iter_mut().zip(&other.sum) {
            *sum += value;
        }
        self.count += other.count;
    }
}

/// The open group most like `group`. A tie goes to `before`, so a chain
/// always ends.
fn nearest(
    groups: &[Option<Group>],
    open: &[usize],
    group: usize,
    before: Option<usize>,
) -> (usize, f32) {
    let similarity = |other: usize| match (&groups[group], &groups[other]) {
        (Some(a), Some(b)) => dot(&a.sum, &b.sum) / (a.count * b.count) as f32,
        _ => f32::NEG_INFINITY,
    };
    let first = before.map(|before| (before, similarity(before)));
    open.iter()
        .filter(|&&other| other != group)
        .map(|&other| (other, similarity(other)))
        .fold(first.unwrap_or((group, f32::NEG_INFINITY)), |best, next| {
            if next.1 > best.1 { next } else { best }
        })
}

/// In lanes, because the compiler may not reorder one running sum of floats.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    const LANES: usize = 16;
    let (a, a_rest) = a.as_chunks::<LANES>();
    let (b, b_rest) = b.as_chunks::<LANES>();
    let mut sums = [0.0_f32; LANES];
    for (a, b) in a.iter().zip(b) {
        for lane in 0..LANES {
            sums[lane] += a[lane] * b[lane];
        }
    }
    let rest: f32 = a_rest.iter().zip(b_rest).map(|(a, b)| a * b).sum();
    sums.iter().sum::<f32>() + rest
}

fn numbered(joined_into: &[usize]) -> Vec<usize> {
    let mut numbers = vec![None; joined_into.len()];
    let mut next = 0;
    (0..joined_into.len())
        .map(|index| {
            let mut root = index;
            while joined_into[root] != root {
                root = joined_into[root];
            }
            *numbers[root].get_or_insert_with(|| {
                next += 1;
                next - 1
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(degrees: f32) -> Vec<f32> {
        let angle = degrees.to_radians();
        vec![angle.cos(), angle.sin()]
    }

    fn clusters(degrees: &[f32], threshold: f32) -> Vec<usize> {
        let vectors: Vec<_> = degrees.iter().map(|&degrees| at(degrees)).collect();
        cluster(
            &vectors.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            threshold,
            &CancelToken::never(),
        )
        .unwrap()
    }

    fn by_search(degrees: &[f32], threshold: f32) -> Vec<usize> {
        let mut groups: Vec<Vec<usize>> = (0..degrees.len()).map(|index| vec![index]).collect();
        let alike = |a: &[usize], b: &[usize]| {
            let pairs = a.iter().flat_map(|a| b.iter().map(move |b| (*a, *b)));
            let sum: f32 = pairs
                .map(|(a, b)| (degrees[a] - degrees[b]).to_radians().cos())
                .sum();
            sum / (a.len() * b.len()) as f32
        };
        loop {
            let mut best = (threshold, None);
            for a in 0..groups.len() {
                for b in a + 1..groups.len() {
                    let similarity = alike(&groups[a], &groups[b]);
                    if similarity >= best.0 {
                        best = (similarity, Some((a, b)));
                    }
                }
            }
            let Some((a, b)) = best.1 else { break };
            let taken = groups.remove(b);
            groups[a].extend(taken);
        }
        groups.sort_by_key(|group| group.iter().min().copied());
        let mut numbers = vec![0; degrees.len()];
        for (number, group) in groups.iter().enumerate() {
            for &member in group {
                numbers[member] = number;
            }
        }
        numbers
    }

    #[test]
    fn chains_find_the_clusters_an_exhaustive_search_does() {
        let mut state = 7_u32;
        for round in 0..200 {
            let degrees: Vec<f32> = (0..round % 23)
                .map(|_| {
                    state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    (state >> 8) as f32 * 360.0 / 16_777_216.0
                })
                .collect();
            assert_eq!(clusters(&degrees, 0.35), by_search(&degrees, 0.35));
        }
    }

    #[test]
    fn equal_voiceprints_are_one_voice() {
        assert_eq!(clusters(&[10.0; 9], 0.35), [0; 9]);
    }
}
