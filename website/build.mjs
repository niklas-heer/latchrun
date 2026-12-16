import { cpSync, readFileSync, rmSync, writeFileSync } from "node:fs";

const file = (name) => new URL(name, import.meta.url);
const version = readFileSync(file("../Cargo.toml"), "utf8")
  .match(/^version = "(\d+\.\d+\.\d+)"$/m)?.[1];
if (!version) throw Error("Missing package version");
rmSync(file("dist"), { recursive: true, force: true });
cpSync(file("public"), file("dist"), { recursive: true });
cpSync(file("../docs/assets/latchrun-icon.svg"), file("dist/latchrun-icon.svg"));
const index = file("dist/index.html");
writeFileSync(index, readFileSync(index, "utf8").replaceAll("{{version}}", version));
console.log("Built latchrun " + version + " in website/dist");
