use color_eyre::{
    Result,
    eyre::{WrapErr, bail, ensure, eyre},
};
use memmap2::Mmap;
use std::{
    cell::RefCell,
    collections::BTreeSet,
    fmt::Write as _,
    fs::{self, File},
    path::Path,
};

thread_local! {
    // One Lua VM per worker thread for syntax and chunk validation
    static THREAD_LUA: RefCell<mlua::Lua> = RefCell::new(mlua::Lua::new());
    // Reusable string buffer
    static THREAD_STRING_BUF: RefCell<String> = RefCell::new(String::with_capacity(32 * 1024));
}

/// Script emission ABI shared with runtime contract definitions.
pub const SCRIPT_ABI_VERSION: u32 = shared::PAPYRUS_SCRIPT_ABI_VERSION;

const SKYRIM_MAGIC: u32 = 0xFA57_C0DE;
const OPCODE_ARGS: [usize; 36] = [
    0, 3, 3, 3, 3, 3, 3, 3, 3, 3, 2, 2, 2, 2, 2, 3, 3, 3, 3, 3, 1, 2, 2, 3, 2, 3, 1, 3, 3, 3, 2, 2,
    3, 3, 4, 4,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PexHeader {
    pub major_version: u8,
    pub minor_version: u8,
    pub game_id: u16,
    pub compilation_time: u64,
    pub source_file: String,
    pub user_name: String,
    pub machine_name: String,
    pub strings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    None,
    Identifier(String),
    String(String),
    Integer(i32),
    Float(f32),
    Bool(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypedName {
    pub name: String,
    pub type_name: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Instruction {
    pub opcode: u8,
    pub args: Vec<Value>,
    pub varargs: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Function {
    pub name: String,
    pub return_type: String,
    pub flags: u8,
    pub params: Vec<TypedName>,
    pub locals: Vec<TypedName>,
    pub instructions: Vec<Instruction>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Variable {
    pub name: String,
    pub type_name: String,
    pub default: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Property {
    pub name: String,
    pub type_name: String,
    pub auto_var: Option<String>,
    pub readable: bool,
    pub writable: bool,
    pub read: Option<Function>,
    pub write: Option<Function>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub name: String,
    pub functions: Vec<Function>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Object {
    pub name: String,
    pub parent: String,
    pub auto_state: String,
    pub variables: Vec<Variable>,
    pub properties: Vec<Property>,
    pub states: Vec<State>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PexFile {
    pub header: PexHeader,
    pub objects: Vec<Object>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BasicBlock {
    pub start: usize,
    pub end: usize,
    pub successors: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlFlowGraph {
    pub blocks: Vec<BasicBlock>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IrInstruction {
    pub pc: usize,
    pub instruction: Instruction,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FunctionIr {
    pub cfg: ControlFlowGraph,
    pub instructions: Vec<IrInstruction>,
}

pub struct ScriptConverter;

impl ScriptConverter {
    pub fn convert_pex_to_luau(input: &Path, output: &Path) -> Result<()> {
        let bytes =
            File::open(input).wrap_err_with(|| format!("failed to open {}", input.display()))?;

        // SAFETY: read-only mapping of a script input this process does not write while it is mapped.
        // An outside truncation or in-place rewrite would fault reads of the map; that
        // risk is accepted here (#633).
        let mmap = unsafe { Mmap::map(&bytes) }
            .wrap_err_with(|| format!("failed to memory-map {}", input.display()))?;

        let pex = Self::parse(&mmap)?;
        Self::verify(&pex)?;

        // Use thread-local reusable scratch string buffer
        THREAD_STRING_BUF.with(|buf_cell| -> Result<()> {
            let mut buf = buf_cell.borrow_mut();
            buf.clear();
            Self::emit_luau_to(&pex, &mut buf)?;

            THREAD_LUA.with(|lua_cell| {
                let lua = lua_cell.borrow();
                lua.load(&*buf)
                    .set_name(input.to_string_lossy())
                    .into_function()
                    .map_err(|err| eyre!("generated invalid Luau: {err}"))?;
                Ok::<(), color_eyre::Report>(())
            })?;

            if let Some(parent) = output.parent() {
                fs::create_dir_all(parent)?;
            }
            // Staged outputs may share an inode with a previous pack via
            // hard link; replace the path instead of writing through it.
            // Through a temporary file and a rename, so a run killed mid-write never leaves a torn
            // script under its final name for a resumed run to accept. The temporary name is
            // unique per call and created exclusively, so two calls for one output can't share it.
            static NEXT_TEMPORARY: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let temporary = output.with_file_name(format!(
                ".{}.{}-{}.partial",
                output.file_name().unwrap_or_default().to_string_lossy(),
                std::process::id(),
                NEXT_TEMPORARY.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .and_then(|mut file| {
                    use std::io::Write as _;
                    file.write_all(buf.as_bytes())
                })
                .and_then(|()| {
                    if output.is_file() {
                        let _ = fs::remove_file(output);
                    }
                    fs::rename(&temporary, output)
                })
                .inspect_err(|_| {
                    let _ = fs::remove_file(&temporary);
                })
                .wrap_err_with(|| format!("failed to write {}", output.display()))?;
            Ok(())
        })
    }

    pub fn parse_header(bytes: &[u8]) -> Result<PexHeader> {
        let mut reader = Reader::new(bytes);
        let mut header = parse_header_prefix(&mut reader)?;
        header.strings = reader.string_table()?;
        Ok(header)
    }

    pub fn parse(bytes: &[u8]) -> Result<PexFile> {
        let mut reader = Reader::new(bytes);
        let mut header = parse_header_prefix(&mut reader)?;
        header.strings = reader.string_table()?;
        let strings = header.strings.clone();
        skip_debug_info(&mut reader, &strings)?;
        let user_flags = reader.u16()? as usize;
        for _ in 0..user_flags {
            reader.string_ref(&strings)?;
            reader.u8()?;
        }
        let object_count = reader.u16()? as usize;
        let mut objects = Vec::with_capacity(object_count);
        for _ in 0..object_count {
            objects.push(parse_object(&mut reader, &strings)?);
        }
        ensure!(
            reader.remaining() == 0,
            "{} trailing bytes after PEX object table",
            reader.remaining()
        );
        Ok(PexFile { header, objects })
    }

    pub fn verify(pex: &PexFile) -> Result<()> {
        ensure!(
            pex.header.game_id == 1,
            "only Skyrim PEX game id 1 is supported"
        );
        ensure!(!pex.objects.is_empty(), "PEX contains no script objects");
        ensure!(
            pex.objects.len() == 1,
            "multi-object PEX files are not supported"
        );
        for object in &pex.objects {
            ensure!(!object.name.is_empty(), "PEX object has an empty name");
            for state in &object.states {
                for function in &state.functions {
                    build_cfg(function).wrap_err_with(|| {
                        format!("invalid function {}.{}", object.name, function.name)
                    })?;
                }
            }
            for property in &object.properties {
                for function in property.read.iter().chain(property.write.iter()) {
                    build_cfg(function).wrap_err_with(|| {
                        format!("invalid property handler {}.{}", object.name, property.name)
                    })?;
                }
            }
        }
        Ok(())
    }

    pub fn emit_luau(pex: &PexFile) -> Result<String> {
        let mut out = String::with_capacity(16 * 1024);
        Self::emit_luau_to(pex, &mut out)?;
        Ok(out)
    }

    /// Emits verified class metadata, instance initialization and functions into a reusable buffer.
    pub fn emit_luau_to(pex: &PexFile, out: &mut String) -> Result<()> {
        let object = pex.objects.first().expect("verified object");

        writeln!(
            out,
            "-- Generated from {} by Mudcrab",
            pex.header.source_file
        )?;
        writeln!(
            out,
            "-- Papyrus bytecode {}.{}; deterministic PC-state lowering",
            pex.header.major_version, pex.header.minor_version
        )?;
        writeln!(out, "local Script = {{}}")?;
        writeln!(out, "Script.__index = Script")?;
        writeln!(out, "Script.__name = {}", lua_string(&object.name))?;
        writeln!(out, "Script.__parent = {}", lua_string(&object.parent))?;
        writeln!(
            out,
            "Script.__autoState = {}",
            lua_string(&object.auto_state)
        )?;
        writeln!(out, "Script.__states = {{ [\"\"] = true,")?;
        for state in &object.states {
            writeln!(
                out,
                "    [{}] = true,",
                lua_string(&state.name.to_ascii_lowercase())
            )?;
        }
        writeln!(out, "}}")?;
        writeln!(out, "Script.__types = {{")?;
        for variable in &object.variables {
            writeln!(
                out,
                "    [{}] = {},",
                lua_string(&variable.name),
                lua_string(&variable.type_name)
            )?;
        }
        writeln!(out, "}}")?;
        writeln!(out, "function Script.new(runtime)")?;
        writeln!(out, "    assert(runtime, \"Papyrus runtime is required\")")?;
        writeln!(
            out,
            "    local self = setmetatable({{ __runtime = runtime, __state = Script.__autoState }}, Script)"
        )?;
        for variable in &object.variables {
            writeln!(
                out,
                "    self[{}] = {}",
                lua_string(&variable.name),
                default_value_expr(&variable.default)
            )?;
        }
        writeln!(out, "    return self")?;
        writeln!(out, "end")?;
        for state in &object.states {
            for function in &state.functions {
                emit_function(out, state, function)?;
            }
        }
        for property in &object.properties {
            if let Some(auto_var) = &property.auto_var {
                if property.readable {
                    writeln!(
                        out,
                        "Script[{}] = function(self) return self.__runtime:get_field(self, {}) end",
                        lua_string(&format!("get_{}", property.name)),
                        lua_string(auto_var)
                    )?;
                }
                if property.writable {
                    writeln!(
                        out,
                        "Script[{}] = function(self, value) self.__runtime:set_field(self, {}, value) end",
                        lua_string(&format!("set_{}", property.name)),
                        lua_string(auto_var)
                    )?;
                }
            }
            if let Some(function) = &property.read {
                let mut named = function.clone();
                named.name = format!("get_{}", property.name);
                emit_function(
                    out,
                    &State {
                        name: String::new(),
                        functions: vec![],
                    },
                    &named,
                )?;
            }
            if let Some(function) = &property.write {
                let mut named = function.clone();
                named.name = format!("set_{}", property.name);
                emit_function(
                    out,
                    &State {
                        name: String::new(),
                        functions: vec![],
                    },
                    &named,
                )?;
            }
        }
        writeln!(out, "return Script")?;
        Ok(())
    }
}

pub fn build_cfg(function: &Function) -> Result<ControlFlowGraph> {
    if function.flags & 0x02 != 0 {
        ensure!(
            function.instructions.is_empty(),
            "native function contains bytecode"
        );
        return Ok(ControlFlowGraph { blocks: vec![] });
    }
    if function.instructions.is_empty() {
        return Ok(ControlFlowGraph { blocks: vec![] });
    }
    let len = function.instructions.len();
    let mut leaders = BTreeSet::from([0usize]);
    for (ip, instruction) in function.instructions.iter().enumerate() {
        if matches!(instruction.opcode, 20..=22) {
            let offset_arg = if instruction.opcode == 20 { 0 } else { 1 };
            let Value::Integer(offset) = instruction.args[offset_arg] else {
                bail!("jump at {ip} has a non-integer offset")
            };
            let target = ip as isize + offset as isize;
            ensure!(
                (0..=len as isize).contains(&target),
                "jump at {ip} targets {target}"
            );
            if target < len as isize {
                leaders.insert(target as usize);
            }
            if ip + 1 < len {
                leaders.insert(ip + 1);
            }
        } else if instruction.opcode == 26 && ip + 1 < len {
            leaders.insert(ip + 1);
        }
    }
    let leaders: Vec<_> = leaders.into_iter().collect();
    let mut blocks = Vec::with_capacity(leaders.len());
    for (index, start) in leaders.iter().copied().enumerate() {
        let end = leaders.get(index + 1).copied().unwrap_or(len);
        let last_ip = end - 1;
        let last = &function.instructions[last_ip];
        let mut successors = Vec::new();
        match last.opcode {
            20 => successors.push(jump_target(last_ip, &last.args[0])?),
            21 | 22 => {
                successors.push(jump_target(last_ip, &last.args[1])?);
                if end < len {
                    successors.push(end);
                }
            }
            26 => {}
            _ if end < len => successors.push(end),
            _ => {}
        }
        successors.sort_unstable();
        successors.dedup();
        blocks.push(BasicBlock {
            start,
            end,
            successors,
        });
    }
    Ok(ControlFlowGraph { blocks })
}

pub fn lower_to_ir(function: &Function) -> Result<FunctionIr> {
    let cfg = build_cfg(function)?;
    let instructions = function
        .instructions
        .iter()
        .cloned()
        .enumerate()
        .map(|(pc, instruction)| IrInstruction { pc, instruction })
        .collect();
    Ok(FunctionIr { cfg, instructions })
}

fn parse_header_prefix(reader: &mut Reader<'_>) -> Result<PexHeader> {
    ensure!(
        reader.u32_be()? == SKYRIM_MAGIC,
        "unsupported or invalid PEX magic"
    );
    let major_version = reader.u8()?;
    let minor_version = reader.u8()?;
    let game_id = reader.u16()?;
    ensure!(
        game_id == 1,
        "only Skyrim PEX files are supported (game id {game_id})"
    );
    Ok(PexHeader {
        major_version,
        minor_version,
        game_id,
        compilation_time: reader.u64()?,
        source_file: reader.wstring()?,
        user_name: reader.wstring()?,
        machine_name: reader.wstring()?,
        strings: vec![],
    })
}

fn skip_debug_info(reader: &mut Reader<'_>, strings: &[String]) -> Result<()> {
    if reader.u8()? == 0 {
        return Ok(());
    }
    reader.u64()?;
    for _ in 0..reader.u16()? {
        reader.string_ref(strings)?;
        reader.string_ref(strings)?;
        reader.string_ref(strings)?;
        reader.u8()?;
        for _ in 0..reader.u16()? {
            reader.u16()?;
        }
    }
    Ok(())
}

fn parse_object(reader: &mut Reader<'_>, strings: &[String]) -> Result<Object> {
    let name = reader.string_ref(strings)?;
    reader.u32()?; // serialized object size; structural reads below remain authoritative
    let parent = reader.string_ref(strings)?;
    reader.string_ref(strings)?; // doc string
    reader.u32()?; // user flags
    let auto_state = reader.string_ref(strings)?;
    let mut variables = Vec::new();
    for _ in 0..reader.u16()? {
        let name = reader.string_ref(strings)?;
        let type_name = reader.string_ref(strings)?;
        reader.u32()?;
        let default = reader.value(strings)?;
        variables.push(Variable {
            name,
            type_name,
            default,
        });
    }
    let mut properties = Vec::new();
    for _ in 0..reader.u16()? {
        let name = reader.string_ref(strings)?;
        let type_name = reader.string_ref(strings)?;
        reader.string_ref(strings)?;
        reader.u32()?;
        let flags = reader.u8()?;
        let (auto_var, read, write) = if flags & 0x04 != 0 {
            (Some(reader.string_ref(strings)?), None, None)
        } else {
            let read = if flags & 0x01 != 0 {
                Some(parse_function(reader, strings, String::new())?)
            } else {
                None
            };
            let write = if flags & 0x02 != 0 {
                Some(parse_function(reader, strings, String::new())?)
            } else {
                None
            };
            (None, read, write)
        };
        properties.push(Property {
            name,
            type_name,
            auto_var,
            readable: flags & 0x01 != 0,
            writable: flags & 0x02 != 0,
            read,
            write,
        });
    }
    let mut states = Vec::new();
    for _ in 0..reader.u16()? {
        let state_name = reader.string_ref(strings)?;
        let mut functions = Vec::new();
        for _ in 0..reader.u16()? {
            let name = reader.string_ref(strings)?;
            functions.push(parse_function(reader, strings, name)?);
        }
        states.push(State {
            name: state_name,
            functions,
        });
    }
    Ok(Object {
        name,
        parent,
        auto_state,
        variables,
        properties,
        states,
    })
}

fn parse_function(reader: &mut Reader<'_>, strings: &[String], name: String) -> Result<Function> {
    let return_type = reader.string_ref(strings)?;
    reader.string_ref(strings)?;
    reader.u32()?;
    let flags = reader.u8()?;
    let params = parse_typed_names(reader, strings)?;
    let locals = parse_typed_names(reader, strings)?;
    let count = reader.u16()? as usize;
    let mut instructions = Vec::with_capacity(count);
    for _ in 0..count {
        let opcode = reader.u8()?;
        let Some(arg_count) = OPCODE_ARGS.get(opcode as usize).copied() else {
            bail!("Fallout/unknown opcode {opcode} in Skyrim PEX")
        };
        let mut args = Vec::with_capacity(arg_count);
        for _ in 0..arg_count {
            args.push(reader.value(strings)?);
        }
        let mut varargs = Vec::new();
        if matches!(opcode, 23..=25) {
            let Value::Integer(count) = reader.value(strings)? else {
                bail!("call vararg count is not an integer")
            };
            ensure!(
                (0..=u16::MAX as i32).contains(&count),
                "invalid call vararg count {count}"
            );
            for _ in 0..count {
                varargs.push(reader.value(strings)?);
            }
        }
        instructions.push(Instruction {
            opcode,
            args,
            varargs,
        });
    }
    Ok(Function {
        name,
        return_type,
        flags,
        params,
        locals,
        instructions,
    })
}

fn parse_typed_names(reader: &mut Reader<'_>, strings: &[String]) -> Result<Vec<TypedName>> {
    let mut names = Vec::new();
    for _ in 0..reader.u16()? {
        names.push(TypedName {
            name: reader.string_ref(strings)?,
            type_name: reader.string_ref(strings)?,
        });
    }
    Ok(names)
}

/// Emits a Luau function with native-call handling or instruction dispatch in bounded chunks.
fn emit_function(out: &mut String, state: &State, function: &Function) -> Result<()> {
    let exported = if state.name.is_empty() {
        function.name.clone()
    } else {
        format!("{}::{}", state.name, function.name)
    };
    write!(out, "Script[{}] = function(self", lua_string(&exported))?;
    for index in 0..function.params.len() {
        write!(out, ", p{index}")?;
    }
    writeln!(out, ")")?;
    writeln!(out, "    local __rt = self.__runtime")?;
    if function.flags & 0x02 != 0 {
        write!(
            out,
            "    return __rt:native(self, {}, {{",
            lua_string(&function.name)
        )?;
        for index in 0..function.params.len() {
            if index > 0 {
                out.push_str(", ");
            }
            write!(out, "p{index}")?;
        }
        writeln!(out, "}})")?;
        writeln!(out, "end")?;
        return Ok(());
    }
    if function.instructions.is_empty() {
        writeln!(out, "    return nil")?;
        writeln!(out, "end")?;
        return Ok(());
    }
    let ir = lower_to_ir(function)?;
    writeln!(out, "    local __v, __locals, __types = {{}}, {{}}, {{}}")?;
    for (index, param) in function.params.iter().enumerate() {
        writeln!(
            out,
            "    __locals[{}], __types[{}], __v[{}] = true, {}, p{index}",
            lua_string(&param.name),
            lua_string(&param.name),
            lua_string(&param.name),
            lua_string(&param.type_name)
        )?;
    }
    for local in &function.locals {
        writeln!(
            out,
            "    __locals[{}], __types[{}] = true, {}",
            lua_string(&local.name),
            lua_string(&local.name),
            lua_string(&local.type_name)
        )?;
    }
    writeln!(
        out,
        "    local function __get(key) if string.lower(key) == \"self\" then return self end local k = __rt:identifier_key(__locals, key) if k then return __v[k] else return __rt:get_field(self, key) end end"
    )?;
    writeln!(
        out,
        "    local function __set(key, value) local k = __rt:identifier_key(__locals, key) if k then __v[k] = value else __rt:set_field(self, key, value) end end"
    )?;
    writeln!(out, "    local __pc = 0")?;
    writeln!(out, "    while true do")?;
    // Luau recursively parses elseif chains. Bound each instruction dispatch
    // to 128 branches without changing jump targets or the interpreter state.
    writeln!(
        out,
        "        if __pc == {} then return nil end",
        ir.instructions.len()
    )?;
    writeln!(
        out,
        "        if __pc < 0 or __pc >= {} then error(\"invalid Papyrus program counter: \" .. tostring(__pc)) end",
        ir.instructions.len()
    )?;
    for chunk in ir.instructions.chunks(128) {
        writeln!(
            out,
            "        if __pc >= {} and __pc <= {} then",
            chunk[0].pc,
            chunk.last().unwrap().pc
        )?;
        for (index, ir_instruction) in chunk.iter().enumerate() {
            let ip = ir_instruction.pc;
            writeln!(
                out,
                "            {} __pc == {ip} then",
                if index == 0 { "if" } else { "elseif" }
            )?;
            emit_instruction(out, ip, &ir_instruction.instruction)?;
        }
        writeln!(out, "            end")?;
        writeln!(out, "            continue")?;
        writeln!(out, "        end")?;
    }
    writeln!(out, "    end")?;
    writeln!(out, "end")?;
    Ok(())
}

/// Emits one instruction, preserving lexical ownership for Parent calls.
fn emit_instruction(out: &mut String, ip: usize, ins: &Instruction) -> Result<()> {
    let a = &ins.args;
    let next = ip + 1;
    let assign = |out: &mut String, dst: &Value, expression: &str| -> Result<()> {
        let Value::Identifier(name) = dst else {
            bail!("opcode {} destination is not an identifier", ins.opcode)
        };
        writeln!(out, "            __set({}, {expression})", lua_string(name))?;
        Ok(())
    };
    let destination_type = || -> Result<String> {
        let Value::Identifier(name) = &a[0] else {
            bail!("opcode {} destination is not an identifier", ins.opcode)
        };
        let name = lua_string(name);
        Ok(format!(
            "__rt:get_field(__types, {name}) or __rt:get_field(Script.__types, {name})"
        ))
    };
    let binary = |out: &mut String, op: &str| -> Result<()> {
        assign(
            out,
            &a[0],
            &format!("{} {op} {}", value_expr(&a[1]), value_expr(&a[2])),
        )
    };
    match ins.opcode {
        0 => {}
        1 | 2 => binary(out, "+")?,
        3 | 4 => binary(out, "-")?,
        5 | 6 => binary(out, "*")?,
        7 | 8 => binary(out, "/")?,
        9 => binary(out, "%")?,
        10 => assign(out, &a[0], &format!("not {}", value_expr(&a[1])))?,
        11 | 12 => assign(out, &a[0], &format!("-{}", value_expr(&a[1])))?,
        13 => assign(out, &a[0], &value_expr(&a[1]))?,
        14 => assign(
            out,
            &a[0],
            &format!("__rt:cast({}, {})", value_expr(&a[1]), destination_type()?),
        )?,
        15 => binary(out, "==")?,
        16 => binary(out, "<")?,
        17 => binary(out, "<=")?,
        18 => binary(out, ">")?,
        19 => binary(out, ">=")?,
        20 => {
            writeln!(out, "            __pc = {}", jump_target(ip, &a[0])?)?;
            writeln!(out, "            continue")?;
            return Ok(());
        }
        21 | 22 => {
            let condition = value_expr(&a[0]);
            let condition = if ins.opcode == 22 {
                format!("not ({condition})")
            } else {
                condition
            };
            writeln!(
                out,
                "            if {condition} then __pc = {} else __pc = {next} end",
                jump_target(ip, &a[1])?
            )?;
            writeln!(out, "            continue")?;
            return Ok(());
        }
        23 => assign(
            out,
            &a[2],
            &format!(
                "__rt:call_method({}, {}, {})",
                value_expr(&a[1]),
                symbol_expr(&a[0]),
                values_table(&ins.varargs)
            ),
        )?,
        24 => assign(
            out,
            &a[1],
            &format!(
                "__rt:call_parent(self, {}, {}, Script.__parent)",
                symbol_expr(&a[0]),
                values_table(&ins.varargs)
            ),
        )?,
        25 => assign(
            out,
            &a[2],
            &format!(
                "__rt:call_static({}, {}, {})",
                symbol_expr(&a[0]),
                symbol_expr(&a[1]),
                values_table(&ins.varargs)
            ),
        )?,
        26 => {
            writeln!(out, "            return {}", value_expr(&a[0]))?;
            return Ok(());
        }
        27 => assign(
            out,
            &a[0],
            &format!(
                "tostring({}) .. tostring({})",
                value_expr(&a[1]),
                value_expr(&a[2])
            ),
        )?,
        28 => assign(
            out,
            &a[2],
            &format!(
                "__rt:get_property({}, {})",
                value_expr(&a[1]),
                symbol_expr(&a[0])
            ),
        )?,
        29 => writeln!(
            out,
            "            __rt:set_property({}, {}, {})",
            value_expr(&a[1]),
            symbol_expr(&a[0]),
            value_expr(&a[2])
        )?,
        30 => assign(
            out,
            &a[0],
            &format!(
                "__rt:array_create({}, {})",
                value_expr(&a[1]),
                destination_type()?
            ),
        )?,
        31 => assign(
            out,
            &a[0],
            &format!("__rt:array_length({})", value_expr(&a[1])),
        )?,
        32 => assign(
            out,
            &a[0],
            &format!(
                "__rt:array_get({}, {}, {})",
                value_expr(&a[1]),
                value_expr(&a[2]),
                destination_type()?
            ),
        )?,
        33 => writeln!(
            out,
            "            __rt:array_set({}, {}, {})",
            value_expr(&a[0]),
            value_expr(&a[1]),
            value_expr(&a[2])
        )?,
        34 => assign(
            out,
            &a[0],
            &format!(
                "__rt:array_find({}, {}, {})",
                value_expr(&a[1]),
                value_expr(&a[2]),
                value_expr(&a[3])
            ),
        )?,
        35 => assign(
            out,
            &a[0],
            &format!(
                "__rt:array_rfind({}, {}, {})",
                value_expr(&a[1]),
                value_expr(&a[2]),
                value_expr(&a[3])
            ),
        )?,
        _ => bail!("unsupported Skyrim opcode {}", ins.opcode),
    }
    writeln!(out, "            __pc = {next}")?;
    Ok(())
}

fn jump_target(ip: usize, value: &Value) -> Result<usize> {
    let Value::Integer(offset) = value else {
        bail!("jump offset is not an integer")
    };
    usize::try_from(ip as isize + *offset as isize).map_err(Into::into)
}

fn value_expr(value: &Value) -> String {
    match value {
        Value::None => "nil".into(),
        Value::Identifier(value) => format!("__get({})", lua_string(value)),
        Value::String(value) => lua_string(value),
        Value::Integer(value) => value.to_string(),
        Value::Float(value) if value.is_finite() => format!("{value:?}"),
        Value::Float(_) => "0/0".into(),
        Value::Bool(value) => value.to_string(),
    }
}

fn symbol_expr(value: &Value) -> String {
    match value {
        Value::Identifier(value) | Value::String(value) => lua_string(value),
        _ => value_expr(value),
    }
}

fn default_value_expr(value: &Value) -> String {
    match value {
        Value::Identifier(value) => {
            format!("runtime:resolve_identifier(self, {})", lua_string(value))
        }
        _ => value_expr(value),
    }
}

fn values_table(values: &[Value]) -> String {
    format!(
        "{{{}}}",
        values.iter().map(value_expr).collect::<Vec<_>>().join(", ")
    )
}

fn lua_string(value: &str) -> String {
    format!("{:?}", value)
}

struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}
impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }
    fn remaining(&self) -> usize {
        self.bytes.len() - self.offset
    }
    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let end = self
            .offset
            .checked_add(count)
            .ok_or_else(|| color_eyre::eyre::eyre!("PEX offset overflow"))?;
        let value = self
            .bytes
            .get(self.offset..end)
            .ok_or_else(|| color_eyre::eyre::eyre!("truncated PEX at offset {}", self.offset))?;
        self.offset = end;
        Ok(value)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u32_be(&mut self) -> Result<u32> {
        self.u32()
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_bits(self.u32()?))
    }
    fn wstring(&mut self) -> Result<String> {
        let length = self.u16()? as usize;
        let start = self.offset;
        String::from_utf8(self.take(length)?.to_vec())
            .map_err(|_| color_eyre::eyre::eyre!("invalid UTF-8 string at PEX offset {start}"))
    }
    fn string_table(&mut self) -> Result<Vec<String>> {
        let count = self.u16()? as usize;
        let mut strings = Vec::with_capacity(count);
        for _ in 0..count {
            strings.push(self.wstring()?);
        }
        Ok(strings)
    }
    fn string_ref(&mut self, strings: &[String]) -> Result<String> {
        let index = self.u16()? as usize;
        strings
            .get(index)
            .cloned()
            .ok_or_else(|| color_eyre::eyre::eyre!("invalid PEX string index {index}"))
    }
    fn value(&mut self, strings: &[String]) -> Result<Value> {
        Ok(match self.u8()? {
            0 => Value::None,
            1 => Value::Identifier(self.string_ref(strings)?),
            2 => Value::String(self.string_ref(strings)?),
            3 => Value::Integer(self.u32()? as i32),
            4 => Value::Float(self.f32()?),
            5 => Value::Bool(self.u8()? != 0),
            kind => bail!("invalid PEX value type {kind}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_strategies::{arbitrary_bytes, config, corrupted};
    use proptest::prelude::*;

    fn minimal_pex() -> Vec<u8> {
        dummy_content::pex::minimal("TestScript").unwrap()
    }

    #[test]
    fn generated_pex_never_panics_under_truncation_or_mutation() {
        let bytes = dummy_content::pex::minimal("Hardening").unwrap();
        for length in 0..bytes.len() {
            let result = std::panic::catch_unwind(|| ScriptConverter::parse(&bytes[..length]));
            assert!(result.is_ok(), "PEX parser panicked at length {length}");
        }
        let mut rng = dummy_content::rng::Rng::new(11);
        for _ in 0..256 {
            let mut mutated = bytes.clone();
            let index = rng.next_u64() as usize % mutated.len();
            mutated[index] ^= 0xff;
            let result = std::panic::catch_unwind(|| ScriptConverter::parse(&mutated));
            assert!(result.is_ok(), "PEX parser panicked on mutation at {index}");
        }
    }

    #[test]
    fn parses_verifies_and_emits_complete_skyrim_pex() {
        let pex = ScriptConverter::parse(&minimal_pex()).unwrap();
        ScriptConverter::verify(&pex).unwrap();
        let luau = ScriptConverter::emit_luau(&pex).unwrap();
        mlua::Lua::new().load(&luau).into_function().unwrap();
        assert!(luau.contains("Script[\"Run\"]"));
    }

    #[test]
    fn converts_pex_file_to_luau_artifact() {
        let temp = tempfile::tempdir().unwrap();
        let input = temp.path().join("test.pex");
        let output = temp.path().join("scripts/test.luau");
        fs::write(&input, minimal_pex()).unwrap();
        ScriptConverter::convert_pex_to_luau(&input, &output).unwrap();
        let generated = fs::read_to_string(output).unwrap();
        assert!(generated.ends_with("return Script\n"));
    }

    #[test]
    fn builds_branching_cfg() {
        let function = Function {
            name: "f".into(),
            return_type: "None".into(),
            flags: 0,
            params: vec![],
            locals: vec![],
            instructions: vec![
                Instruction {
                    opcode: 22,
                    args: vec![Value::Bool(false), Value::Integer(2)],
                    varargs: vec![],
                },
                Instruction {
                    opcode: 26,
                    args: vec![Value::None],
                    varargs: vec![],
                },
                Instruction {
                    opcode: 26,
                    args: vec![Value::None],
                    varargs: vec![],
                },
            ],
        };
        let cfg = build_cfg(&function).unwrap();
        assert_eq!(cfg.blocks[0].successors, vec![1, 2]);
    }

    #[test]
    fn accepts_empty_functions_and_jumps_to_function_exit() {
        let empty = Function {
            name: "empty".into(),
            return_type: "None".into(),
            flags: 0,
            params: vec![],
            locals: vec![],
            instructions: vec![],
        };
        assert!(build_cfg(&empty).unwrap().blocks.is_empty());

        let jumping = Function {
            instructions: vec![Instruction {
                opcode: 20,
                args: vec![Value::Integer(1)],
                varargs: vec![],
            }],
            ..empty
        };
        assert_eq!(build_cfg(&jumping).unwrap().blocks[0].successors, vec![1]);
    }

    /// Verifies a large generated function compiles and executes jumps across dispatch chunk boundaries.
    #[test]
    fn large_dispatch_compiles_and_preserves_cross_chunk_jumps() {
        let mut instructions = vec![
            Instruction {
                opcode: 0,
                args: vec![],
                varargs: vec![]
            };
            2048
        ];
        instructions[0] = Instruction {
            opcode: 20,
            args: vec![Value::Integer(1024)],
            varargs: vec![],
        };
        instructions[1024] = Instruction {
            opcode: 21,
            args: vec![Value::Bool(true), Value::Integer(-896)],
            varargs: vec![],
        };
        instructions[128] = Instruction {
            opcode: 20,
            args: vec![Value::Integer(-1)],
            varargs: vec![],
        };
        instructions[127] = Instruction {
            opcode: 20,
            args: vec![Value::Integer(1920)],
            varargs: vec![],
        };
        instructions[2047] = Instruction {
            opcode: 26,
            args: vec![Value::Integer(42)],
            varargs: vec![],
        };
        let function = Function {
            name: "large".into(),
            return_type: "Int".into(),
            flags: 0,
            params: vec![],
            locals: vec![],
            instructions,
        };
        let mut source = String::from("local Script = {}\n");
        emit_function(
            &mut source,
            &State {
                name: String::new(),
                functions: vec![],
            },
            &function,
        )
        .unwrap();
        source.push_str("return Script.large({})\n");
        assert_eq!(mlua::Lua::new().load(&source).eval::<i32>().unwrap(), 42);
    }

    #[test]
    fn array_opcodes_execute_through_fixed_length_runtime_helpers() {
        let id = |name: &str| Value::Identifier(name.into());
        let int = Value::Integer;
        let instructions = [
            (30, vec![id("array"), int(5)]),
            (33, vec![id("array"), int(2), int(9)]),
            (31, vec![id("length"), id("array")]),
            (32, vec![id("value"), id("array"), int(2)]),
            (34, vec![id("first"), id("array"), int(9), int(0)]),
            (35, vec![id("last"), id("array"), int(9), int(-1)]),
            (32, vec![id("oob_read"), id("array"), int(5)]),
            (33, vec![id("array"), int(-1), int(99)]),
        ];
        let mut source = String::from(
            "local Script, __types, __v = { __types = {} }, { array = 'Int[]', value = 'Int', oob_read = 'Int' }, {}\n local __pc\n             local __rt = ...\n             local function __get(key) return __v[key] end\n             local function __set(key, value) __v[key] = value end\n",
        );
        for (pc, (opcode, args)) in instructions.into_iter().enumerate() {
            let instruction = Instruction {
                opcode,
                args,
                varargs: vec![],
            };
            emit_instruction(&mut source, pc, &instruction).unwrap();
        }
        assert!(!source.contains('#'), "{source}");
        source.push_str(
            "return __v.length, __v.value, __v.first, __v.last, __v.oob_read, #__rt.messages",
        );

        let lua = mlua::Lua::new();
        let runtime: mlua::Table = lua
            .load(include_str!("../../shared/src/papyrus_runtime.luau"))
            .eval()
            .unwrap();
        let runtime: mlua::Table = runtime
            .get::<mlua::Function>("new")
            .unwrap()
            .call(())
            .unwrap();
        let values: (i32, i32, i32, i32, i32, i32) = lua.load(&source).call(runtime).unwrap();
        assert_eq!(values, (5, 9, 2, 2, 0, 2));
    }

    #[test]
    fn guard_converter_never_emits_hash_length_on_arrays() {
        let id = |name: &str| Value::Identifier(name.into());
        let int = Value::Integer;
        // Exercise ArrayCreate (30), ArrayLength (31), ArrayGet (32), ArraySet (33),
        // ArrayFind (34), ArrayRFind (35), Cast (14), and indexed iteration over holes.
        let run = Function {
            name: "Run".into(),
            return_type: "Int".into(),
            flags: 0,
            params: vec![
                TypedName {
                    name: "a".into(),
                    type_name: "ObjectReference".into(),
                },
                TypedName {
                    name: "b".into(),
                    type_name: "ObjectReference".into(),
                },
            ],
            locals: vec![
                TypedName {
                    name: "refs".into(),
                    type_name: "ObjectReference[]".into(),
                },
                TypedName {
                    name: "forms".into(),
                    type_name: "Form[]".into(),
                },
                TypedName {
                    name: "len".into(),
                    type_name: "Int".into(),
                },
                TypedName {
                    name: "i".into(),
                    type_name: "Int".into(),
                },
                TypedName {
                    name: "cond".into(),
                    type_name: "Bool".into(),
                },
                TypedName {
                    name: "elem".into(),
                    type_name: "Form".into(),
                },
                TypedName {
                    name: "count".into(),
                    type_name: "Int".into(),
                },
                TypedName {
                    name: "found".into(),
                    type_name: "Int".into(),
                },
                TypedName {
                    name: "rfound".into(),
                    type_name: "Int".into(),
                },
                TypedName {
                    name: "none_idx".into(),
                    type_name: "Int".into(),
                },
                TypedName {
                    name: "none_ridx".into(),
                    type_name: "Int".into(),
                },
            ],
            instructions: vec![
                // 0: refs = new ObjectReference[5] (all-None)
                Instruction {
                    opcode: 30,
                    args: vec![id("refs"), int(5)],
                    varargs: vec![],
                },
                // 1: refs[1] = a (None at start index 0, middle 2..3, end 4)
                Instruction {
                    opcode: 33,
                    args: vec![id("refs"), int(1), id("a")],
                    varargs: vec![],
                },
                // 2: refs[3] = b
                Instruction {
                    opcode: 33,
                    args: vec![id("refs"), int(3), id("b")],
                    varargs: vec![],
                },
                // 3: forms = refs as Form[]
                Instruction {
                    opcode: 14,
                    args: vec![id("forms"), id("refs")],
                    varargs: vec![],
                },
                // 4: len = forms.Length
                Instruction {
                    opcode: 31,
                    args: vec![id("len"), id("forms")],
                    varargs: vec![],
                },
                // 5: found = forms.Find(b, 0) -> 3 (across holes at 0 and 2)
                Instruction {
                    opcode: 34,
                    args: vec![id("found"), id("forms"), id("b"), int(0)],
                    varargs: vec![],
                },
                // 6: rfound = forms.RFind(a, -1) -> 1 (across holes at 4 and 2)
                Instruction {
                    opcode: 35,
                    args: vec![id("rfound"), id("forms"), id("a"), int(-1)],
                    varargs: vec![],
                },
                // 7: none_idx = forms.Find(None, 1) -> 2
                Instruction {
                    opcode: 34,
                    args: vec![id("none_idx"), id("forms"), Value::None, int(1)],
                    varargs: vec![],
                },
                // 8: none_ridx = forms.RFind(None, -1) -> 4
                Instruction {
                    opcode: 35,
                    args: vec![id("none_ridx"), id("forms"), Value::None, int(-1)],
                    varargs: vec![],
                },
                // 9..17: iterate i = 0..len-1, count non-None elements (expected 2)
                Instruction {
                    opcode: 13,
                    args: vec![id("i"), int(0)],
                    varargs: vec![],
                },
                Instruction {
                    opcode: 13,
                    args: vec![id("count"), int(0)],
                    varargs: vec![],
                },
                // 11: cond = i < len
                Instruction {
                    opcode: 16,
                    args: vec![id("cond"), id("i"), id("len")],
                    varargs: vec![],
                },
                // 12: jmpf cond -> 18
                Instruction {
                    opcode: 22,
                    args: vec![id("cond"), int(6)],
                    varargs: vec![],
                },
                // 13: elem = forms[i]
                Instruction {
                    opcode: 32,
                    args: vec![id("elem"), id("forms"), id("i")],
                    varargs: vec![],
                },
                // 14: cond = elem == None
                Instruction {
                    opcode: 15,
                    args: vec![id("cond"), id("elem"), Value::None],
                    varargs: vec![],
                },
                // 15: jmpt cond -> 17
                Instruction {
                    opcode: 21,
                    args: vec![id("cond"), int(2)],
                    varargs: vec![],
                },
                // 16: count = count + 1
                Instruction {
                    opcode: 1,
                    args: vec![id("count"), id("count"), int(1)],
                    varargs: vec![],
                },
                // 17: i = i + 1; jmp 11
                Instruction {
                    opcode: 1,
                    args: vec![id("i"), id("i"), int(1)],
                    varargs: vec![],
                },
                Instruction {
                    opcode: 20,
                    args: vec![int(-7)],
                    varargs: vec![],
                },
                // 19: return len*10000 + count*1000 + found*100 + rfound*10 + none_idx + none_ridx*100000
                Instruction {
                    opcode: 26,
                    args: vec![id("len")],
                    varargs: vec![],
                },
            ],
        };
        // Patch pc 18 target: pc 18 + (-7) == 11 (loop head). Verify pack result via instance fields.
        let pex = PexFile {
            header: PexHeader {
                major_version: 3,
                minor_version: 2,
                game_id: 1,
                compilation_time: 0,
                source_file: "ArrayGuard.psc".into(),
                user_name: String::new(),
                machine_name: String::new(),
                strings: vec![],
            },
            objects: vec![Object {
                name: "ArrayGuard".into(),
                parent: String::new(),
                auto_state: String::new(),
                variables: vec![
                    Variable {
                        name: "OutSummary".into(),
                        type_name: "Int".into(),
                        default: Value::Integer(0),
                    },
                    Variable {
                        name: "OutArray".into(),
                        type_name: "Form[]".into(),
                        default: Value::None,
                    },
                ],
                properties: vec![],
                states: vec![State {
                    name: String::new(),
                    functions: vec![run],
                }],
            }],
        };
        let mut pex = pex;
        // Record count, found, rfound, none_idx, none_ridx into OutArray/return before exiting.
        let instructions = &mut pex.objects[0].states[0].functions[0].instructions;
        let tail = vec![
            Instruction {
                opcode: 13,
                args: vec![id("OutArray"), id("forms")],
                varargs: vec![],
            },
            Instruction {
                opcode: 33,
                args: vec![id("forms"), int(0), id("count")],
                varargs: vec![],
            },
            Instruction {
                opcode: 33,
                args: vec![id("forms"), int(2), id("found")],
                varargs: vec![],
            },
            Instruction {
                opcode: 33,
                args: vec![id("forms"), int(4), id("rfound")],
                varargs: vec![],
            },
            Instruction {
                opcode: 5,
                args: vec![id("OutSummary"), id("none_idx"), int(10)],
                varargs: vec![],
            },
            Instruction {
                opcode: 1,
                args: vec![id("OutSummary"), id("OutSummary"), id("none_ridx")],
                varargs: vec![],
            },
            Instruction {
                opcode: 26,
                args: vec![id("len")],
                varargs: vec![],
            },
        ];
        instructions.pop();
        // Loop exit jumps from pc 12 (+6 = 18) -> wait: 12 + 7 = 19. Update pc 12 offset!
        instructions[12].args[1] = int(7);
        instructions.extend(tail);

        ScriptConverter::verify(&pex).unwrap();
        let luau = ScriptConverter::emit_luau(&pex).unwrap();
        assert!(
            !luau.contains('#'),
            "converter emitted `#` operator in generated Luau:\n{luau}"
        );

        let lua = mlua::Lua::new();
        let runtime_mod: mlua::Table = lua
            .load(include_str!("../../shared/src/papyrus_runtime.luau"))
            .eval()
            .unwrap();
        let runtime: mlua::Table = runtime_mod
            .get::<mlua::Function>("new")
            .unwrap()
            .call(())
            .unwrap();
        let script_class: mlua::Table = lua.load(&luau).eval().unwrap();
        let instance: mlua::Table = script_class
            .get::<mlua::Function>("new")
            .unwrap()
            .call(runtime.clone())
            .unwrap();
        let a = lua.create_table().unwrap();
        let b = lua.create_table().unwrap();
        let call_method: mlua::Function = runtime.get("call_method").unwrap();
        let len: i32 = call_method
            .call((runtime, instance.clone(), "Run", vec![a, b]))
            .unwrap();
        assert_eq!(len, 5);
        assert_eq!(instance.get::<i32>("OutSummary").unwrap(), 24);
        let out_arr: mlua::Table = instance.get("OutArray").unwrap();
        assert_eq!(out_arr.get::<i32>(1).unwrap(), 2); // count of non-None elements
        assert_eq!(out_arr.get::<i32>(3).unwrap(), 3); // found b at index 3
        assert_eq!(out_arr.get::<i32>(5).unwrap(), 1); // rfound a at index 1
    }

    fn parse_and_emit(bytes: &[u8]) {
        if let Ok(pex) = ScriptConverter::parse(bytes)
            && ScriptConverter::verify(&pex).is_ok()
        {
            let _ = ScriptConverter::emit_luau(&pex);
        }
    }

    #[derive(Debug, Clone)]
    enum ArrayOp {
        Set { index: i32, value: Option<i32> },
        Get { index: i32 },
        Length,
        Find { value: Option<i32>, start: i32 },
        RFind { value: Option<i32>, start: i32 },
        Cast,
    }

    fn array_op_strategy(max_index: i32) -> impl Strategy<Value = ArrayOp> {
        prop_oneof![
            (
                -2..=max_index + 2,
                prop_oneof![Just(None), (1..=4i32).prop_map(Some)],
            )
                .prop_map(|(index, value)| ArrayOp::Set { index, value }),
            (-2..=max_index + 2).prop_map(|index| ArrayOp::Get { index }),
            Just(ArrayOp::Length),
            (
                prop_oneof![Just(None), (1..=4i32).prop_map(Some)],
                -2..=max_index + 2,
            )
                .prop_map(|(value, start)| ArrayOp::Find { value, start }),
            (
                prop_oneof![Just(None), (1..=4i32).prop_map(Some)],
                -2..=max_index + 2,
            )
                .prop_map(|(value, start)| ArrayOp::RFind { value, start }),
            Just(ArrayOp::Cast),
        ]
    }

    proptest! {
        #![proptest_config(config(128))]

        #[test]
        fn pex_never_panics_on_arbitrary_bytes(tail in arbitrary_bytes(512)) {
            // The magic and a supported version, so the tables are reached.
            let mut bytes = minimal_pex()[..8].to_vec();
            bytes.extend_from_slice(&tail);
            parse_and_emit(&bytes);
        }

        #[test]
        fn corrupted_pex_never_panics(bytes in corrupted(minimal_pex())) {
            parse_and_emit(&bytes);
        }

        #[test]
        fn array_opcodes_match_oracle_under_random_operations(
            length in prop_oneof![Just(0usize), Just(1usize), Just(5usize), 0..=40usize],
            ops in prop::collection::vec(array_op_strategy(42), 1..=25),
        ) {
            let id = |name: &str| Value::Identifier(name.into());
            let int = Value::Integer;
            let opt_val = |v: Option<i32>| match v {
                Some(n) => Value::Integer(n),
                None => Value::None,
            };

            let mut oracle: Vec<Option<i32>> = vec![None; length];
            let mut expected_results: Vec<i32> = Vec::new();
            let mut instructions = vec![Instruction {
                opcode: 30,
                args: vec![id("arr"), int(i32::try_from(length).unwrap())],
                varargs: vec![],
            }];
            let mut faulted_keys = std::collections::BTreeSet::new();

            for op in &ops {
                match *op {
                    ArrayOp::Set { index, value } => {
                        instructions.push(Instruction {
                            opcode: 33,
                            args: vec![id("arr"), int(index), opt_val(value)],
                            varargs: vec![],
                        });
                        if let Ok(idx) = usize::try_from(index)
                            && idx < oracle.len()
                        {
                            oracle[idx] = value;
                        } else {
                            faulted_keys.insert(format!("write:{index}"));
                        }
                    }
                    ArrayOp::Get { index } => {
                        instructions.push(Instruction {
                            opcode: 32,
                            args: vec![id("out_obj"), id("arr"), int(index)],
                            varargs: vec![],
                        });
                        instructions.push(Instruction {
                            opcode: 14,
                            args: vec![id("out_int"), id("out_obj")],
                            varargs: vec![],
                        });
                        let val = if let Ok(idx) = usize::try_from(index)
                            && idx < oracle.len()
                        {
                            oracle[idx].unwrap_or(0)
                        } else {
                            faulted_keys.insert(format!("read:{index}"));
                            0
                        };
                        expected_results.push(val);
                    }
                    ArrayOp::Length => {
                        instructions.push(Instruction {
                            opcode: 31,
                            args: vec![id("out_int"), id("arr")],
                            varargs: vec![],
                        });
                        expected_results.push(i32::try_from(oracle.len()).unwrap());
                    }
                    ArrayOp::Find { value, start } => {
                        instructions.push(Instruction {
                            opcode: 34,
                            args: vec![id("out_int"), id("arr"), opt_val(value), int(start)],
                            varargs: vec![],
                        });
                        let first = usize::try_from(start.max(0)).unwrap();
                        let found = (first..oracle.len())
                            .find(|&idx| oracle[idx] == value)
                            .map_or(-1, |idx| i32::try_from(idx).unwrap());
                        expected_results.push(found);
                    }
                    ArrayOp::RFind { value, start } => {
                        instructions.push(Instruction {
                            opcode: 35,
                            args: vec![id("out_int"), id("arr"), opt_val(value), int(start)],
                            varargs: vec![],
                        });
                        let found = if oracle.is_empty() {
                            -1
                        } else {
                            let first = usize::try_from(start)
                                .ok()
                                .filter(|&idx| idx < oracle.len())
                                .unwrap_or(oracle.len() - 1);
                            (0..=first)
                                .rev()
                                .find(|&idx| oracle[idx] == value)
                                .map_or(-1, |idx| i32::try_from(idx).unwrap())
                        };
                        expected_results.push(found);
                    }
                    ArrayOp::Cast => {
                        instructions.push(Instruction {
                            opcode: 14,
                            args: vec![id("arr"), id("arr")],
                            varargs: vec![],
                        });
                    }
                }
                if matches!(
                    op,
                    ArrayOp::Get { .. }
                        | ArrayOp::Length
                        | ArrayOp::Find { .. }
                        | ArrayOp::RFind { .. }
                ) {
                    instructions.push(Instruction {
                        opcode: 33,
                        args: vec![
                            id("results"),
                            int(i32::try_from(expected_results.len() - 1).unwrap()),
                            id("out_int"),
                        ],
                        varargs: vec![],
                    });
                }
            }

            let mut source = format!(
                "local Script, __types, __v = {{ __types = {{}} }}, {{ arr = 'ObjectReference[]', out_obj = 'ObjectReference', out_int = 'Int', results = 'Int[]' }}, {{}}\n\
                 local __pc\nlocal __rt = ...\n\
                 local function __get(key) return __v[key] end\n\
                 local function __set(key, value) __v[key] = value end\n\
                 __v.results = __rt:array_create({}, 'Int[]')\n",
                expected_results.len()
            );
            for (pc, instruction) in instructions.into_iter().enumerate() {
                emit_instruction(&mut source, pc, &instruction).unwrap();
            }
            prop_assert!(!source.contains('#'));
            source.push_str("return __v.results, __rt:array_length(__v.arr), #__rt.messages");

            let lua = mlua::Lua::new();
            let runtime_mod: mlua::Table = lua
                .load(include_str!("../../shared/src/papyrus_runtime.luau"))
                .eval()
                .unwrap();
            let runtime: mlua::Table = runtime_mod
                .get::<mlua::Function>("new")
                .unwrap()
                .call(())
                .unwrap();
            let (results_tbl, final_len, msg_count): (mlua::Table, usize, usize) =
                lua.load(&source).call(runtime).unwrap();
            prop_assert_eq!(final_len, oracle.len());
            prop_assert_eq!(msg_count, faulted_keys.len());
            for (idx, expected) in expected_results.iter().enumerate() {
                let actual: i32 = results_tbl.get(idx + 1).unwrap();
                prop_assert_eq!(actual, *expected);
            }
        }
    }
}
