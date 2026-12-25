// Windows release binaries must be valid PE32+ x64 (AMD64) executables that
// do not depend on non-inbox MSVC redistributable DLLs.
// This mirrors glibc-baseline.ts by checking binary headers and import tables
// before execution or publication without invoking the candidate executable.

const MZ_MAGIC = 0x5a4d;
const PE_SIGNATURE = 0x00004550;
const IMAGE_FILE_MACHINE_AMD64 = 0x8664;
const PE32_PLUS_MAGIC = 0x020b;
const COFF_HEADER_SIZE = 20;
const OPTIONAL_HEADER_DATA_DIR_COUNT_OFFSET = 108;
const OPTIONAL_HEADER_DATA_DIR_OFFSET = 112;
const DATA_DIRECTORY_ENTRY_SIZE = 8;
const IMPORT_DIRECTORY_INDEX = 1;
const DELAY_IMPORT_DIRECTORY_INDEX = 13;
const SECTION_HEADER_SIZE = 40;
const IMPORT_DESCRIPTOR_SIZE = 20;
const DELAY_IMPORT_DESCRIPTOR_SIZE = 32;
const MAX_DLL_NAME_BYTES = 512;

// Match non-inbox MSVC runtime DLLs while allowing Windows inbox DLLs such as
// msvcp_win.dll, msvcrt.dll, and api-ms-win-crt-*.dll.
const MSVC_REDIST_DLL_PATTERN =
  /^(?:vcruntime\d*|msvcp\d+|msvcr\d+|vcomp\d*|concrt\d*|mfc\d+)(?:_[a-z0-9_]+)?[du]{0,2}\.dll$/i;

interface PeHeader {
  optionalHeaderOffset: number;
  optionalHeaderSize: number;
  numberOfSections: number;
}

interface PeSection {
  virtualAddress: number;
  sizeOfRawData: number;
  pointerToRawData: number;
}

function parsePeHeader(bytes: Buffer, label: string): PeHeader {
  if (bytes.length < 64) {
    throw new Error(`${label} is too small to be a valid PE x64 binary`);
  }
  if (bytes.readUInt16LE(0) !== MZ_MAGIC) {
    throw new Error(`${label} is not a PE binary (missing MZ signature)`);
  }
  const peOffset = bytes.readUInt32LE(0x3c);
  if (peOffset < 64 || peOffset + 26 > bytes.length) {
    throw new Error(`${label} has an invalid PE header offset`);
  }
  if (bytes.readUInt32LE(peOffset) !== PE_SIGNATURE) {
    throw new Error(`${label} has an invalid PE signature`);
  }
  const machine = bytes.readUInt16LE(peOffset + 4);
  if (machine !== IMAGE_FILE_MACHINE_AMD64) {
    throw new Error(
      `${label} is not an x64 PE binary (COFF machine 0x${machine.toString(16)})`,
    );
  }
  const numberOfSections = bytes.readUInt16LE(peOffset + 6);
  const optionalHeaderSize = bytes.readUInt16LE(peOffset + 20);
  if (optionalHeaderSize < 2) {
    throw new Error(`${label} is missing its PE optional header`);
  }
  const optionalHeaderOffset = peOffset + 4 + COFF_HEADER_SIZE;
  const optionalMagic = bytes.readUInt16LE(optionalHeaderOffset);
  if (optionalMagic !== PE32_PLUS_MAGIC) {
    throw new Error(
      `${label} is not a PE32+ binary (optional header magic 0x${optionalMagic.toString(16)})`,
    );
  }
  return { optionalHeaderOffset, optionalHeaderSize, numberOfSections };
}

function readDataDirectoryRva(
  bytes: Buffer,
  optionalHeaderOffset: number,
  optionalHeaderSize: number,
  numberOfRvaAndSizes: number,
  index: number,
  name: string,
  label: string,
): number {
  if (numberOfRvaAndSizes <= index) {
    return 0;
  }
  const relativeOffset =
    OPTIONAL_HEADER_DATA_DIR_OFFSET + index * DATA_DIRECTORY_ENTRY_SIZE;
  const absoluteOffset = optionalHeaderOffset + relativeOffset;
  if (
    relativeOffset + DATA_DIRECTORY_ENTRY_SIZE > optionalHeaderSize ||
    absoluteOffset + DATA_DIRECTORY_ENTRY_SIZE > bytes.length
  ) {
    throw new Error(`${label} has a truncated PE ${name} data directory`);
  }
  return bytes.readUInt32LE(absoluteOffset);
}

function parseSections(
  bytes: Buffer,
  sectionTableOffset: number,
  numberOfSections: number,
  label: string,
): PeSection[] {
  const tableEnd = sectionTableOffset + numberOfSections * SECTION_HEADER_SIZE;
  if (tableEnd > bytes.length) {
    throw new Error(`${label} has a truncated PE section table`);
  }
  const sections: PeSection[] = [];
  for (let i = 0; i < numberOfSections; i += 1) {
    const offset = sectionTableOffset + i * SECTION_HEADER_SIZE;
    sections.push({
      virtualAddress: bytes.readUInt32LE(offset + 12),
      sizeOfRawData: bytes.readUInt32LE(offset + 16),
      pointerToRawData: bytes.readUInt32LE(offset + 20),
    });
  }
  return sections;
}

function resolveRva(
  sections: PeSection[],
  rva: number,
  fileLength: number,
): { offset: number; end: number } | null {
  for (const section of sections) {
    if (section.sizeOfRawData === 0 || section.pointerToRawData === 0) {
      continue;
    }
    if (
      rva >= section.virtualAddress &&
      rva < section.virtualAddress + section.sizeOfRawData
    ) {
      const offset = section.pointerToRawData + (rva - section.virtualAddress);
      const end = Math.min(
        section.pointerToRawData + section.sizeOfRawData,
        fileLength,
      );
      return offset < end ? { offset, end } : null;
    }
  }
  return null;
}

function readNullTerminatedAscii(
  bytes: Buffer,
  sections: PeSection[],
  rva: number,
  label: string,
  context: string,
): string {
  const region = resolveRva(sections, rva, bytes.length);
  if (!region) {
    throw new Error(
      `${label} has an invalid PE ${context} RVA 0x${rva.toString(16)}`,
    );
  }
  const limit = Math.min(region.end, region.offset + MAX_DLL_NAME_BYTES);
  for (let cursor = region.offset; cursor < limit; cursor += 1) {
    const byte = bytes.readUInt8(cursor);
    if (byte === 0) {
      if (cursor === region.offset) {
        throw new Error(`${label} has an empty PE ${context}`);
      }
      return bytes.subarray(region.offset, cursor).toString("ascii");
    }
    if (byte < 0x20 || byte > 0x7e) {
      throw new Error(`${label} has a non-ASCII PE ${context}`);
    }
  }
  throw new Error(`${label} has an unterminated or overlong PE ${context}`);
}

function isAllZero(bytes: Buffer, offset: number, length: number): boolean {
  for (let i = 0; i < length; i += 1) {
    if (bytes[offset + i] !== 0) {
      return false;
    }
  }
  return true;
}

function readStandardImports(
  bytes: Buffer,
  sections: PeSection[],
  tableRva: number,
  label: string,
  addImport: (name: string) => void,
): void {
  const region = resolveRva(sections, tableRva, bytes.length);
  if (!region) {
    throw new Error(
      `${label} has an invalid PE import table RVA 0x${tableRva.toString(16)}`,
    );
  }
  for (
    let cursor = region.offset;
    cursor + IMPORT_DESCRIPTOR_SIZE <= region.end;
    cursor += IMPORT_DESCRIPTOR_SIZE
  ) {
    if (isAllZero(bytes, cursor, IMPORT_DESCRIPTOR_SIZE)) {
      return;
    }
    const nameRva = bytes.readUInt32LE(cursor + 12);
    if (nameRva === 0) {
      throw new Error(
        `${label} has a PE import descriptor with a zero DLL name RVA`,
      );
    }
    addImport(
      readNullTerminatedAscii(bytes, sections, nameRva, label, "import DLL"),
    );
  }
  throw new Error(`${label} has an unterminated PE import table`);
}

function readDelayImports(
  bytes: Buffer,
  sections: PeSection[],
  tableRva: number,
  label: string,
  addImport: (name: string) => void,
): void {
  const region = resolveRva(sections, tableRva, bytes.length);
  if (!region) {
    throw new Error(
      `${label} has an invalid PE delay-import table RVA 0x${tableRva.toString(16)}`,
    );
  }
  for (
    let cursor = region.offset;
    cursor + DELAY_IMPORT_DESCRIPTOR_SIZE <= region.end;
    cursor += DELAY_IMPORT_DESCRIPTOR_SIZE
  ) {
    if (isAllZero(bytes, cursor, DELAY_IMPORT_DESCRIPTOR_SIZE)) {
      return;
    }
    const attrs = bytes.readUInt32LE(cursor);
    if ((attrs & 1) === 0) {
      throw new Error(
        `${label} uses an unsupported legacy VA delay-import descriptor`,
      );
    }
    const nameRva = bytes.readUInt32LE(cursor + 4);
    if (nameRva === 0) {
      throw new Error(
        `${label} has a PE delay-import descriptor with a zero DLL name RVA`,
      );
    }
    addImport(
      readNullTerminatedAscii(
        bytes,
        sections,
        nameRva,
        label,
        "delay-import DLL",
      ),
    );
  }
  throw new Error(`${label} has an unterminated PE delay-import table`);
}

/** Validate PE32+ x64 headers and list standard and delay-loaded DLL imports. */
export function readPeImports(bytes: Buffer, label: string): string[] {
  const { optionalHeaderOffset, optionalHeaderSize, numberOfSections } =
    parsePeHeader(bytes, label);
  if (
    optionalHeaderSize < OPTIONAL_HEADER_DATA_DIR_OFFSET ||
    optionalHeaderOffset + OPTIONAL_HEADER_DATA_DIR_OFFSET > bytes.length
  ) {
    return [];
  }
  const numberOfRvaAndSizes = bytes.readUInt32LE(
    optionalHeaderOffset + OPTIONAL_HEADER_DATA_DIR_COUNT_OFFSET,
  );
  const importRva = readDataDirectoryRva(
    bytes,
    optionalHeaderOffset,
    optionalHeaderSize,
    numberOfRvaAndSizes,
    IMPORT_DIRECTORY_INDEX,
    "import",
    label,
  );
  const delayImportRva = readDataDirectoryRva(
    bytes,
    optionalHeaderOffset,
    optionalHeaderSize,
    numberOfRvaAndSizes,
    DELAY_IMPORT_DIRECTORY_INDEX,
    "delay-import",
    label,
  );
  if (importRva === 0 && delayImportRva === 0) {
    return [];
  }
  const sections = parseSections(
    bytes,
    optionalHeaderOffset + optionalHeaderSize,
    numberOfSections,
    label,
  );
  const imports: string[] = [];
  const seen = new Set<string>();
  const addImport = (dllName: string): void => {
    const key = dllName.toLowerCase();
    if (!seen.has(key)) {
      seen.add(key);
      imports.push(dllName);
    }
  };
  if (importRva !== 0) {
    readStandardImports(bytes, sections, importRva, label, addImport);
  }
  if (delayImportRva !== 0) {
    readDelayImports(bytes, sections, delayImportRva, label, addImport);
  }
  return imports;
}

/** Validate that `bytes` is a PE32+ x64 executable with zero MSVC redist imports. */
export function checkPeX64(bytes: Buffer, label: string): void {
  const imports = readPeImports(bytes, label);
  const forbidden = imports.filter((name) =>
    MSVC_REDIST_DLL_PATTERN.test(name),
  );
  if (forbidden.length > 0) {
    throw new Error(
      `${label} imports non-inbox MSVC redistributable DLL(s): ${forbidden.join(", ")}`,
    );
  }
}
