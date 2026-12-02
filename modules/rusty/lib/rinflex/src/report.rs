use std::fmt::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use lotto::base::envvar::EnvScope;

use crate::error::Error;

/// A program instruction. Used for result reporting.
#[derive(Clone, Debug)]
pub struct Instruction {
    /// Program path.
    pub path: PathBuf,

    /// Offset of the instruction.
    pub offset: u64,
}

impl Instruction {
    fn has_path(&self) -> bool {
        !self.path.as_os_str().is_empty()
    }

    /// Obtain the source line.
    fn display_source_impl(&self, offset: u64) -> Result<String, Error> {
        if !self.has_path() {
            return Ok(String::new());
        }
        let output = Command::new("addr2line")
            .arg("-e")
            .arg(&self.path)
            .arg("-f")
            .arg("-C")
            .arg(&format!("{:x}", offset))
            .output()?;
        output_to_string(output)
    }

    /// Obtain the assembly code.
    fn display_assembly_impl(&self) -> Result<String, Error> {
        if !self.has_path() {
            return Ok(String::new());
        }
        if self.offset == 0 {
            return Ok(format!("NO ASSEMBLY FOR INVALID OFFSET {}", self.offset));
        }
        let mut objdump = Command::new("objdump")
            .arg("-d")
            .arg("-Mintel")
            .arg(&self.path)
            .stdout(Stdio::piped())
            .spawn()?;
        let grep = Command::new("grep")
            .arg("-A1")
            .arg("-B1")
            .arg(&format!("{:x}", self.offset))
            .stdin(objdump.stdout.take().unwrap())
            .output()?;
        let result = output_to_string(grep);
        let _ = objdump.wait();
        result
    }

    fn with_lotto_disabled(f: impl FnOnce() -> Result<String, Error>) -> Result<String, Error> {
        let _disable = EnvScope::unset("LD_PRELOAD");
        f()
    }

    pub fn display_source(&self) -> Result<String, Error> {
        Self::with_lotto_disabled(|| self.display_source_impl(self.offset.saturating_sub(1)))
    }

    pub fn display_assembly(&self) -> Result<String, Error> {
        Self::with_lotto_disabled(|| self.display_assembly_impl())
    }

    /// Display a return address, locating its source within the preceding call.
    pub fn display(&self) -> Result<String, Error> {
        Self::with_lotto_disabled(|| {
            let mut res = String::new();
            let assembly = self.display_assembly_impl()?;
            let source = self.display_source_impl(self.offset.saturating_sub(1))?;
            write!(res, "{}", source).unwrap();
            write!(res, "{}", assembly).unwrap();
            Ok(res)
        })
    }
}

fn output_to_string(output: Output) -> Result<String, Error> {
    if output.status.success() {
        let res = String::from_utf8_lossy(&output.stdout);
        Ok(res.to_string())
    } else {
        let res = String::from_utf8_lossy(&output.stderr);
        Err(Error::SubprocessFailure(res.to_string()))
    }
}

/// Strip directories from absolute paths in `text`, keeping only file
/// names, to keep reports short and independent of the host layout.
///
/// A path is a run of non-whitespace starting with `/` at the beginning
/// of a word or right after one of `:[(=,`. Other slashes (e.g. `3/5`)
/// are left alone.
pub fn strip_path_dirs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev: Option<char> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let at_path_start = c == '/'
            && match prev {
                None => true,
                Some(p) => p.is_whitespace() || ":[(=,".contains(p),
            };
        if !at_path_start {
            out.push(c);
            prev = Some(c);
            continue;
        }
        // Path ends at whitespace or a closing delimiter.
        let mut end = text.len();
        let mut last_slash = i;
        while let Some(&(j, d)) = chars.peek() {
            if d.is_whitespace() || ",])".contains(d) {
                end = j;
                break;
            }
            if d == '/' {
                last_slash = j;
            }
            chars.next();
        }
        out.push_str(&text[last_slash + 1..end]);
        prev = text[..end].chars().next_back();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::strip_path_dirs;

    #[test]
    fn strips_directories() {
        assert_eq!(
            strip_path_dirs("pc: /home/u/bin/prog:0x0000000000001234, cat: X"),
            "pc: prog:0x0000000000001234, cat: X"
        );
        assert_eq!(
            strip_path_dirs("main\n/home/u/src/a.c:12 (discriminator 1)\n"),
            "main\na.c:12 (discriminator 1)\n"
        );
        assert_eq!(
            strip_path_dirs("[id:1, type:MA_READ, pc:/x/y/prog:0x10]"),
            "[id:1, type:MA_READ, pc:prog:0x10]"
        );
        assert_eq!(strip_path_dirs("seen 3/5 a/b"), "seen 3/5 a/b");
    }
}
