use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

const RECENT_MS: i64 = 2 * 60 * 60 * 1000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const WEEK_MS: i64 = 7 * DAY_MS;
const REPEAT_PENALTY: f64 = 12.0;

#[derive(Debug, Clone)]
pub struct Signals {
    pub seed_track: Option<i64>,
    pub seed_artists: Vec<i64>,
    pub genres: Vec<String>,
    pub related: Vec<i64>,
    pub similar_artists: Vec<i64>,
    pub excluded: Vec<i64>,
    pub now_ms: i64,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: i64,
    pub artists: Vec<i64>,
    pub genres: Vec<String>,
    pub favorite: bool,
    pub plays: i64,
    pub skips: i64,
    pub last_played_ms: Option<i64>,
}

pub fn select(signals: &Signals, candidates: &[Candidate], limit: usize) -> Vec<i64> {
    if limit == 0 {
        return Vec::new();
    }
    let excluded: HashSet<i64> = signals
        .excluded
        .iter()
        .copied()
        .chain(signals.seed_track)
        .collect();
    let related: HashMap<i64, usize> = signals
        .related
        .iter()
        .enumerate()
        .map(|(rank, id)| (*id, rank))
        .collect();
    let similar_artists: HashMap<i64, usize> = signals
        .similar_artists
        .iter()
        .enumerate()
        .map(|(rank, id)| (*id, rank))
        .collect();
    let seed_artists: HashSet<i64> = signals.seed_artists.iter().copied().collect();
    let genres: HashSet<&str> = signals.genres.iter().map(String::as_str).collect();

    let mut remaining: Vec<&Candidate> = candidates
        .iter()
        .filter(|candidate| !excluded.contains(&candidate.id))
        .collect();
    remaining.sort_by_key(|candidate| candidate.id);
    let scores: Vec<f64> = remaining
        .iter()
        .map(|candidate| {
            score(
                signals,
                candidate,
                &related,
                &similar_artists,
                &seed_artists,
                &genres,
            )
        })
        .collect();
    let mut pool: Vec<(f64, &Candidate)> = scores.into_iter().zip(remaining).collect();

    let mut chosen = Vec::with_capacity(limit);
    let mut artist_counts: HashMap<i64, usize> = HashMap::new();
    while chosen.len() < limit {
        let mut best: Option<(usize, f64, i64)> = None;
        for (position, (base, candidate)) in pool.iter().enumerate() {
            let repeats = candidate
                .artists
                .iter()
                .map(|artist| artist_counts.get(artist).copied().unwrap_or(0))
                .max()
                .unwrap_or(0);
            let adjusted = base - REPEAT_PENALTY * as_f64(repeats);
            let better = match best {
                None => true,
                Some((_, best_score, best_id)) => match adjusted.total_cmp(&best_score) {
                    Ordering::Greater => true,
                    Ordering::Equal => candidate.id < best_id,
                    Ordering::Less => false,
                },
            };
            if better {
                best = Some((position, adjusted, candidate.id));
            }
        }
        let Some((position, _, _)) = best else {
            break;
        };
        let (_, candidate) = pool.swap_remove(position);
        chosen.push(candidate.id);
        for artist in &candidate.artists {
            *artist_counts.entry(*artist).or_default() += 1;
        }
    }
    chosen
}

fn score(
    signals: &Signals,
    candidate: &Candidate,
    related: &HashMap<i64, usize>,
    similar_artists: &HashMap<i64, usize>,
    seed_artists: &HashSet<i64>,
    genres: &HashSet<&str>,
) -> f64 {
    let mut score = 0.0;
    if let Some(rank) = related.get(&candidate.id) {
        score += 36.0 / (1.0 + as_f64(*rank)).sqrt();
    }
    if let Some(rank) = candidate
        .artists
        .iter()
        .filter_map(|artist| similar_artists.get(artist))
        .min()
    {
        score += 24.0 / (1.0 + as_f64(*rank) * 0.25);
    }
    if candidate
        .artists
        .iter()
        .any(|artist| seed_artists.contains(artist))
    {
        score += 18.0;
    }
    if candidate
        .genres
        .iter()
        .any(|genre| genres.contains(genre.as_str()))
    {
        score += 8.0;
    }
    if candidate.favorite {
        score += 6.0;
    }
    let plays = count_f64(candidate.plays);
    let skips = count_f64(candidate.skips);
    score += plays.ln_1p() * 1.5;
    score -= skips.sqrt() * 3.0;
    if let Some(last) = candidate.last_played_ms {
        let age = signals.now_ms.saturating_sub(last);
        if age < RECENT_MS {
            score -= 20.0;
        } else if age < DAY_MS {
            score -= 6.0;
        } else if age < WEEK_MS {
            score -= 1.5;
        }
    }
    score
}

fn as_f64(value: impl TryInto<u32>) -> f64 {
    f64::from(value.try_into().unwrap_or(u32::MAX))
}

fn count_f64(value: i64) -> f64 {
    f64::from(u32::try_from(value.max(0)).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signals(related: &[i64], similar_artists: &[i64], excluded: &[i64]) -> Signals {
        Signals {
            seed_track: Some(1),
            seed_artists: vec![10],
            genres: vec!["Rock".to_owned()],
            related: related.to_vec(),
            similar_artists: similar_artists.to_vec(),
            excluded: excluded.to_vec(),
            now_ms: 100 * DAY_MS,
        }
    }

    fn candidate(id: i64, artists: &[i64], genres: &[&str]) -> Candidate {
        Candidate {
            id,
            artists: artists.to_vec(),
            genres: genres.iter().map(|genre| (*genre).to_owned()).collect(),
            favorite: false,
            plays: 0,
            skips: 0,
            last_played_ms: None,
        }
    }

    #[test]
    fn the_seed_and_queued_tracks_are_left_out() {
        let candidates = [
            candidate(1, &[10], &["Rock"]),
            candidate(2, &[20], &["Rock"]),
            candidate(3, &[30], &["Rock"]),
            candidate(4, &[40], &["Pop"]),
        ];
        let chosen = select(&signals(&[], &[], &[2]), &candidates, 10);
        assert_eq!(chosen, [3, 4]);
        assert!(!chosen.contains(&1));
        assert!(!chosen.contains(&2));
    }

    #[test]
    fn related_similar_and_tagged_tracks_lead() {
        let candidates = [
            candidate(2, &[20], &["Pop"]),
            candidate(3, &[30], &["Jazz"]),
            candidate(4, &[40], &["Rock"]),
            candidate(5, &[10], &["Pop"]),
            candidate(6, &[50], &["Rock"]),
        ];
        let chosen = select(&signals(&[3, 6], &[20], &[]), &candidates, 10);
        assert_eq!(chosen, [3, 6, 2, 5, 4]);
    }

    #[test]
    fn favorites_and_plays_raise_a_track_and_skips_lower_it() {
        let mut liked = candidate(2, &[20], &["Pop"]);
        liked.favorite = true;
        liked.plays = 5;
        let plain = candidate(3, &[30], &["Pop"]);
        let mut skipped = candidate(4, &[40], &["Pop"]);
        skipped.skips = 3;
        skipped.last_played_ms = Some(100 * DAY_MS - 60_000);
        let mut recent = candidate(5, &[50], &["Pop"]);
        recent.plays = 5;
        recent.last_played_ms = Some(100 * DAY_MS - 60_000);
        let chosen = select(
            &signals(&[], &[], &[]),
            &[skipped, plain, liked, recent],
            10,
        );
        assert_eq!(chosen, [2, 3, 5, 4]);
    }

    #[test]
    fn one_artist_does_not_take_over_the_list() {
        let candidates = [
            candidate(2, &[20], &[]),
            candidate(3, &[20], &[]),
            candidate(4, &[30], &[]),
            candidate(5, &[20], &[]),
            candidate(6, &[20], &[]),
        ];
        let chosen = select(&signals(&[], &[], &[]), &candidates, 3);
        assert_eq!(chosen, [2, 4, 3]);
    }
}
