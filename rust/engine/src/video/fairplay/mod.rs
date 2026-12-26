//! The FairPlay key of the old way to mirror a screen: what the sender wraps in "ekey".

#[rustfmt::skip]
#[allow(clippy::all)]
mod garble;
#[rustfmt::skip]
#[allow(clippy::all)]
mod playfair;
#[rustfmt::skip]
#[allow(clippy::all, dead_code)]
mod tables;

pub const KEY_MESSAGE_LEN: usize = 164;

/// The key in "ekey". `message`: the third message of fp-setup. None for a mode which doesn't exist.
pub fn unwrap_key(message: &[u8; KEY_MESSAGE_LEN], ekey: &[u8; 72]) -> Option<[u8; 16]> {
    (message[12] <= 3).then(|| playfair::playfair_decrypt(message, ekey))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fuzz::fuzz;

    fn bytes<const N: usize>(hex: &str) -> [u8; N] {
        std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap())
    }

    /// (from the tests of RustPlay, made with the C code of UxPlay)
    #[rustfmt::skip]
    const KNOWN: [(&str, &str, &str); 4] = [
        (
            "0b02e536034ed61ab049b85600d63ffc7d556bc86d9a9c82edc1cd6969986c34787fd0c073e7260c564894e02f9ac4ed41a81ee038492a4efd2a10306d86a02e633279d2fa78fb9c9e87ffc2adb31833d935355b2dc8f4718623a771b764ce50bb85371ff65aebe97b77c3bb76f5390653f3ded05e6f214442be06d8e66cbeb3fe07b842b791fd4823bdee93b036dd38e73284772d83e535335575ac537be75f419b15c5",
            "351810ebaab376fada0fed9ba9db677896bf3b09ade8ba41673983d991e133ca7d9ebb12f2d3b043c096d79782d437ff01e935130d2f64040996a61c81202a8d43dd555726a69eb7",
            "fcbb12946540ca9add3bba0d8c04dd03",
        ),
        (
            "a70b7df5038991b18a9e66e701fe734606c31cdad8ce0f9e16a040097f47f80bf361b666ee0b7be5aaa9cdbc35ffd452500c1c5c8ca3276e5ffcd8e849d2ca3ae73b93707726a99b092319e49b7779c84bd37e00bb1362794c5774abcf137c0d522d52213ebf6638464e078c8dce75069b423daf88adc3be9c3c3abd43a03729d1b959a9c5506a4104ee85b933bf6533957d6054930acb609ca8980aeadfa1f2eec83665",
            "587ba8550e731be6e9bd3c57eb953d74cbd9a8570358b90acf065b15c8dedb852764c1dc851907eaf8cad3535632a655cb9cda48e9d93ce3a905fe088e029bd80e0c4020ed4a0366",
            "9e05db02ad95242356b2df1b7f88d561",
        ),
        (
            "7f3f6dd303a335bcdac75cb902dbf9ade23e138e717bb11cd7e272105ddc1273ea6906a1e7b3cca69b0ed4c7828e6a4826b5005d27df3ee4de98b3c035f98e1d393d5c9421e9306a2d1ae0832f92986ba8e51ca08f1a89d8162429a8b33e810c171604ebac4d6d5b9630d230dc7167c422e61a05eb6692c2274ebdf2bfdae85f12bfabf08b5309191a7e42d7a8c0a80a990f47cf5972ea09d5df6727fa5db5f0f25abb38",
            "68ecd85cd1fd7a1cc08a6772e7d089549de1290a4287499352587acb218e46a1a266bd02fcd7d8eb8c46db01bb856419bf0bffb110bda8fe026c3969976a86d03a622f41f3338bd1",
            "6f54971628bd1bf5b6322899f9c73131",
        ),
        (
            "04269d6f03147b2bc6fdabf0037fcf81d2556ef33ffb00579e804ba09556cd669382b5d3cce99dcf64e738c0dff331345ac1c47608ac2953fe73b43526962ab49777e2c1a101af699f684301884f1fb72c84a8087eb494c80aaa049050fd2ccb6fcb427ee42032e7dba54f2c20ae5f0fdf440c9556f632ec194f83de1b9f6052764e916475c71b4f53f0de7967646e1a654a01b96da641c71a87a5d901570982da48fb2f",
            "c1c1e9f825ba9f2713f33e11f0ba367f1e0ada722fe16b7171e695995b9486bc34fa5c2586ab7dbe31a869f59fc341fa538f8e4cdadad73868bd045d370c5573cf470a26ef1acb8f",
            "0605802d564b7d068d3a1b3296b8a662",
        ),
    ];

    #[test]
    fn unwraps_known_keys() {
        for (message, ekey, key) in KNOWN {
            assert_eq!(unwrap_key(&bytes(message), &bytes(ekey)), Some(bytes(key)));
        }
        let mut wrong = [0; KEY_MESSAGE_LEN];
        wrong[12] = 4;
        assert_eq!(unwrap_key(&wrong, &[0; 72]), None);
    }

    #[test]
    fn any_key_message() {
        let (message, ekey): ([u8; KEY_MESSAGE_LEN], [u8; 72]) = (bytes(KNOWN[0].0), bytes(KNOWN[0].1));
        fuzz(200, |random| {
            let mut message = random.damaged(&message);
            message.resize(KEY_MESSAGE_LEN, 0);
            let mut ekey = random.damaged(&ekey);
            ekey.resize(72, 0);
            let _ = unwrap_key(&message.try_into().unwrap(), &ekey.try_into().unwrap());
        });
    }
}
