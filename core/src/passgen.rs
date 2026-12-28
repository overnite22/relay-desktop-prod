//! Générateur de mots de passe et de phrases de passe. L'aléa vient du
//! générateur cryptographique du système (`OsRng`), sans biais de modulo.
//! Mêmes règles et même liste de mots que Relay web (`web/src/passgen.ts`).

use rand::rngs::OsRng;
use rand::{Rng, TryRngCore};
use zeroize::Zeroizing;

pub const MIN_LENGTH: usize = 6;
pub const MAX_LENGTH: usize = 128;
pub const MIN_WORDS: usize = 3;
pub const MAX_WORDS: usize = 12;

const LOWER: &str = "abcdefghijklmnopqrstuvwxyz";
const UPPER: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const DIGITS: &str = "0123456789";
/// Sans guillemets, accent grave, barre oblique inverse ni espace, qui
/// obligent à échapper le mot de passe dans un script ou un fichier.
const SYMBOLS: &str = "!#$%&()*+,-./:;<=>?@[]^_{}~";
/// Caractères faciles à confondre à la lecture.
const AMBIGUOUS: &str = "0Oo1lI";

/// Liste composée pour Relay (mots français courants sans accent, 4 à 8
/// lettres), distribuée sous la licence du projet.
const WORDS: &str = include_str!("data/mots_fr.txt");

pub fn words() -> Vec<&'static str> {
    WORDS.lines().filter(|w| !w.is_empty()).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct PasswordOptions {
    pub length: usize,
    pub lower: bool,
    pub upper: bool,
    pub digits: bool,
    pub symbols: bool,
    /// Écarte les caractères ambigus (0 O o 1 l I).
    pub readable: bool,
}

impl Default for PasswordOptions {
    fn default() -> Self {
        PasswordOptions {
            length: 20,
            lower: true,
            upper: true,
            digits: true,
            symbols: true,
            readable: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PhraseOptions {
    pub words: usize,
    pub separator: String,
    pub capitalize: bool,
    /// Ajoute un chiffre à la fin d'un mot tiré au hasard.
    pub digit: bool,
}

impl Default for PhraseOptions {
    fn default() -> Self {
        PhraseOptions {
            words: 6,
            separator: "-".into(),
            capitalize: false,
            digit: false,
        }
    }
}

/// Secret généré et son entropie, en bits, pour qui connaît les réglages.
pub struct Generated {
    pub text: Zeroizing<String>,
    pub bits: f64,
}

fn classes(o: &PasswordOptions) -> Vec<Vec<char>> {
    [(o.lower, LOWER), (o.upper, UPPER), (o.digits, DIGITS), (o.symbols, SYMBOLS)]
        .into_iter()
        .filter(|(on, _)| *on)
        .map(|(_, set)| set.chars().filter(|c| !o.readable || !AMBIGUOUS.contains(*c)).collect())
        .collect()
}

/// Tirage uniforme parmi les mots de passe qui contiennent chaque classe
/// cochée : un tirage sans l'une d'elles est rejeté en entier.
pub fn password(o: &PasswordOptions) -> Result<Generated, String> {
    let classes = classes(o);
    if classes.is_empty() {
        return Err("Cochez au moins une classe de caractères.".into());
    }
    if !(MIN_LENGTH..=MAX_LENGTH).contains(&o.length) {
        return Err(format!("Longueur : de {MIN_LENGTH} à {MAX_LENGTH} caractères."));
    }
    let pool: Vec<char> = classes.concat();
    let mut rng = OsRng.unwrap_err();
    loop {
        let mut text = Zeroizing::new(String::with_capacity(o.length));
        for _ in 0..o.length {
            text.push(pool[rng.random_range(0..pool.len())]);
        }
        if classes.iter().all(|c| text.chars().any(|x| c.contains(&x))) {
            let sizes: Vec<usize> = classes.iter().map(Vec::len).collect();
            return Ok(Generated {
                text,
                bits: password_bits(&sizes, o.length),
            });
        }
    }
}

/// log2 du nombre de mots de passe possibles (inclusion-exclusion : au moins
/// un caractère de chaque classe).
fn password_bits(sizes: &[usize], length: usize) -> f64 {
    let total: usize = sizes.iter().sum();
    let share: f64 = (0..1u32 << sizes.len())
        .map(|mask| {
            let out: usize = (0..sizes.len()).filter(|i| mask >> i & 1 == 1).map(|i| sizes[i]).sum();
            let sign = if mask.count_ones() % 2 == 0 { 1.0 } else { -1.0 };
            sign * ((total - out) as f64 / total as f64).powi(length as i32)
        })
        .sum();
    length as f64 * (total as f64).log2() + share.log2()
}

pub fn phrase(o: &PhraseOptions) -> Result<Generated, String> {
    if !(MIN_WORDS..=MAX_WORDS).contains(&o.words) {
        return Err(format!("Nombre de mots : de {MIN_WORDS} à {MAX_WORDS}."));
    }
    if o.separator.chars().count() > 3 || o.separator.chars().any(char::is_control) {
        return Err("Séparateur : 3 caractères au plus.".into());
    }
    let list = words();
    let mut rng = OsRng.unwrap_err();
    let digit = o.digit.then(|| (rng.random_range(0..o.words), rng.random_range(0..10u32)));
    let mut text = Zeroizing::new(String::with_capacity(o.words * 12));
    for i in 0..o.words {
        if i > 0 {
            text.push_str(&o.separator);
        }
        let word = list[rng.random_range(0..list.len())];
        let (first, rest) = word.split_at(1);
        if o.capitalize {
            text.push_str(&first.to_ascii_uppercase());
        } else {
            text.push_str(first);
        }
        text.push_str(rest);
        if let Some((_, d)) = digit.filter(|(at, _)| *at == i) {
            text.push_str(&d.to_string());
        }
    }
    let extra = if o.digit { ((o.words * 10) as f64).log2() } else { 0.0 };
    Ok(Generated {
        text,
        bits: o.words as f64 * (list.len() as f64).log2() + extra,
    })
}

/// Niveau (0 à 3) et libellé pour une entropie donnée.
pub fn strength(bits: f64) -> (i32, &'static str) {
    match bits {
        b if b < 50.0 => (0, "faible"),
        b if b < 70.0 => (1, "correct"),
        b if b < 100.0 => (2, "fort"),
        _ => (3, "très fort"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_list_is_clean() {
        let w = words();
        assert_eq!(w.len(), 2048);
        assert!(w
            .iter()
            .all(|w| (4..=8).contains(&w.len()) && w.chars().all(|c| c.is_ascii_lowercase())));
        assert!(w.windows(2).all(|p| p[0] < p[1]), "liste triée et sans doublon");
    }

    #[test]
    fn passwords_follow_the_options() {
        let o = PasswordOptions::default();
        for _ in 0..200 {
            let p = password(&o).unwrap().text;
            assert_eq!(p.chars().count(), 20);
            assert!(!p.chars().any(|c| AMBIGUOUS.contains(c)), "{}", *p);
            for set in [LOWER, UPPER, DIGITS, SYMBOLS] {
                assert!(p.chars().any(|c| set.contains(c)));
            }
        }
        let digits = PasswordOptions {
            length: 6,
            lower: false,
            upper: false,
            symbols: false,
            readable: false,
            digits: true,
        };
        let g = password(&digits).unwrap();
        assert!(g.text.chars().all(|c| c.is_ascii_digit()));
        assert!((g.bits - 6.0 * 10f64.log2()).abs() < 1e-9);
        assert_ne!(*password(&o).unwrap().text, *password(&o).unwrap().text);
    }

    #[test]
    fn invalid_options_are_refused() {
        let none = PasswordOptions {
            lower: false,
            upper: false,
            digits: false,
            symbols: false,
            ..Default::default()
        };
        assert!(password(&none).is_err());
        for length in [0, 5, 129] {
            assert!(password(&PasswordOptions {
                length,
                ..Default::default()
            })
            .is_err());
        }
        assert!(phrase(&PhraseOptions {
            words: 2,
            ..Default::default()
        })
        .is_err());
        assert!(phrase(&PhraseOptions {
            separator: "----".into(),
            ..Default::default()
        })
        .is_err());
    }

    #[test]
    fn entropy_counts_every_class_once() {
        // 2 classes de 1 et 1 caractère sur 2 positions : ab, ba → 1 bit.
        assert!((password_bits(&[1, 1], 2) - 1.0).abs() < 1e-9);
        assert!((password_bits(&[26], 8) - 8.0 * 26f64.log2()).abs() < 1e-9);
        assert!(password_bits(&[26, 26, 10, 27], 128).is_finite());
    }

    #[test]
    fn phrases() {
        let g = phrase(&PhraseOptions::default()).unwrap();
        assert_eq!(g.text.split('-').count(), 6);
        assert!((g.bits - 66.0).abs() < 1e-9);
        let o = PhraseOptions {
            words: 4,
            separator: ".".into(),
            capitalize: true,
            digit: true,
        };
        let g = phrase(&o).unwrap();
        assert!(g.text.split('.').all(|w| w.starts_with(|c: char| c.is_ascii_uppercase())));
        assert_eq!(g.text.chars().filter(char::is_ascii_digit).count(), 1);
        assert_eq!(strength(g.bits).0, 0, "{} bits", g.bits);
        assert_eq!(strength(120.0), (3, "très fort"));
    }
}
