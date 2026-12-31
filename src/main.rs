use lacx::codec;

use std::env;
use std::fs;
use std::process::ExitCode;

const USAGE: &str = "usage: lacx encode [--preset fast|default|best] <in.wav> <out.lacx>
       lacx decode <in.lacx> <out.wav>
       lacx verify <in.lacx>";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = match args.first() {
        Some(c) => c.as_str(),
        None => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let mut preset = codec::Preset::Default;
    let mut rest = &args[1..];
    if cmd == "encode" && rest.first().map(|s| s.as_str()) == Some("--preset") {
        if rest.len() < 3 {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
        preset = match rest[1].as_str() {
            "fast" => codec::Preset::Fast,
            "default" => codec::Preset::Default,
            "best" => codec::Preset::Best,
            other => {
                eprintln!("unknown preset {other}\n{USAGE}");
                return ExitCode::from(2);
            }
        };
        rest = &rest[2..];
    }
    match (cmd, rest.len()) {
        ("encode", 2) | ("decode", 2) | ("verify", 1) => {}
        ("encode" | "decode" | "verify", _) => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
        _ => {
            eprintln!("unknown command {cmd}\n{USAGE}");
            return ExitCode::from(2);
        }
    }
    let path_in = &rest[0];
    let input = match fs::read(path_in) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{path_in}: {e}");
            return ExitCode::from(1);
        }
    };
    match cmd {
        "encode" => {
            let w = match codec::read_wav(&input) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("{path_in}: {e}");
                    return ExitCode::from(1);
                }
            };
            let output = match codec::try_encode_with_preset(&w, preset) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("{path_in}: {e}");
                    return ExitCode::from(1);
                }
            };
            write_out(&rest[1], &output)
        }
        "decode" => {
            let w = match codec::decode(&input) {
                Ok(w) => w,
                Err(e) => {
                    eprintln!("{path_in}: {e}");
                    return ExitCode::from(1);
                }
            };
            let output = match codec::try_write_wav(&w) {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("{path_in}: {e}");
                    return ExitCode::from(1);
                }
            };
            write_out(&rest[1], &output)
        }
        _ => match codec::decode(&input) {
            Ok(w) => {
                let frames = w.samples.len() / w.channels as usize;
                println!(
                    "{path_in}: ok ({} frames, {} channel(s), {}-bit, {} Hz)",
                    frames, w.channels, w.bits, w.sample_rate
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{path_in}: {e}");
                ExitCode::from(1)
            }
        },
    }
}

fn write_out(path: &str, output: &[u8]) -> ExitCode {
    if let Err(e) = fs::write(path, output) {
        eprintln!("{path}: {e}");
        return ExitCode::from(1);
    }
    println!("{path}: {} bytes", output.len());
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_roundtrips() {
        let w = codec::Wav { channels: 2, sample_rate: 48000, bits: 16, samples: vec![i16::MAX as i32, i16::MIN as i32, 7, -7] };
        let back = codec::read_wav(&codec::write_wav(&w)).unwrap();
        assert_eq!(back.samples, w.samples);
        assert_eq!(back.bits, 16);
        assert_eq!(back.channels, 2);
        assert_eq!(back.sample_rate, 48000);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(codec::read_wav(b"not a wav").is_err());
        assert!(codec::decode(b"junk").is_err());
    }
}
