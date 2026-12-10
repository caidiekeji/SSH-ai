// Shared host connection form — single source of truth used by BOTH the
// ServerPanel quick-connect modal and the Settings > SSH manager.
// Keeps field layout, private-key upload and ConnectionConfig mapping in one
// place (component reuse instead of two drifting copies).

import { useState } from "react";
import { ipc } from "../ipc";
import { Icon } from "./Icon";
import type { ConnectionConfig, KeyAlgorithm, KeyFormat, Transport } from "../types";
import { TRANSPORT_LABEL } from "../types";

export interface HostFormValues {
  /** ssh | telnet | raw — decides which fields below apply. */
  transport: Transport;
  name: string;
  host: string;
  port: number;
  username: string;
  authMethod: "password" | "publickey";
  /** SSH password (password auth) or key passphrase (publickey auth). */
  password: string;
  keyPath: string;
  keyFileName: string;
  /** Optional group label for the saved-session list. */
  group: string;
}

export const emptyHostForm = (): HostFormValues => ({
  transport: "ssh",
  name: "",
  host: "",
  port: 22,
  username: "root",
  authMethod: "password",
  password: "",
  keyPath: "",
  keyFileName: "",
  group: "",
});

/** Build a ConnectionConfig for saveConnection. Pass an existing id to edit. */
export function connFromForm(form: HostFormValues, id: string): ConnectionConfig {
  const ssh = form.transport === "ssh";
  return {
    id,
    name: form.name || form.host,
    host: form.host,
    port: Number(form.port) || defaultPort(form.transport),
    username: ssh ? form.username : "",
    auth_method: ssh ? form.authMethod : "password",
    transport: form.transport,
    key_path: ssh && form.authMethod === "publickey" ? form.keyPath || null : null,
    group: form.group.trim(),
  };
}

/** Prefill the form from a saved connection (edit mode). Secrets stay empty:
 *  they live in the keychain and only change when the user re-types them. */
export function formFromConn(c: ConnectionConfig): HostFormValues {
  const transport: Transport = c.transport === "telnet" || c.transport === "raw" ? c.transport : "ssh";
  return {
    transport,
    name: c.name === c.host ? "" : c.name,
    host: c.host,
    port: c.port,
    username: c.username,
    authMethod: c.auth_method === "publickey" ? "publickey" : "password",
    password: "",
    keyPath: c.key_path || "",
    keyFileName: "",
    group: c.group || "",
  };
}

/** Private-key file upload hook: writes the key body to the app-private
 *  keys dir and fills keyPath/keyFileName. */
export function useKeyUpload(
  setForm: React.Dispatch<React.SetStateAction<HostFormValues>>,
  setErr?: (msg: string) => void,
) {
  const [keyBusy, setKeyBusy] = useState(false);
  const onKeyFile = async (e: React.ChangeEvent<HTMLInputElement>) => {
    const f = e.target.files?.[0];
    if (!f) return;
    setKeyBusy(true);
    setErr?.("");
    try {
      const content = await f.text();
      const path = await ipc.saveUploadedKey(`key-${Date.now()}`, content);
      setForm((prev) => ({ ...prev, keyPath: path, keyFileName: f.name }));
    } catch (err) {
      setErr?.(String(err));
    } finally {
      setKeyBusy(false);
      e.target.value = "";
    }
  };
  return { keyBusy, onKeyFile };
}

/** Default port per transport (telnet 23; raw has no standard — 23 is the
 *  most common TCP-serial bridge port after 22). */
export const defaultPort = (t: Transport): number =>
  t === "ssh" ? 22 : t === "telnet" ? 23 : 23;

/** Quick key-pair generator. Produces OpenSSH / PKCS#8 / legacy PEM keys via
 *  the system ssh-keygen and fills the private-key path of the form. */
function KeyGenPanel(
  {
    setForm,
    setErr,
  }: {
    setForm: React.Dispatch<React.SetStateAction<HostFormValues>>;
    setErr?: (msg: string) => void;
  },
) {
  const [open, setOpen] = useState(false);
  const [algorithm, setAlgorithm] = useState<KeyAlgorithm>("ed25519");
  const [bits, setBits] = useState(4096);
  const [format, setFormat] = useState<KeyFormat>("openssh");
  const [passphrase, setPassphrase] = useState("");
  const [name, setName] = useState(() => `id_${Date.now().toString(36)}`);
  const [busy, setBusy] = useState(false);
  const [result, setResult] = useState<string>("");

  const generate = async () => {
    setBusy(true);
    setResult("");
    try {
      const out = await ipc.generateKeyPair({
        algorithm,
        bits: algorithm === "rsa" || algorithm === "ecdsa" ? bits : null,
        passphrase: passphrase || null,
        name,
        format,
        rfc4716: false,
      });
      // The generated private key becomes the form's key; the passphrase is
      // already in the keychain under the key path, so connecting is seamless.
      setForm((prev) => ({
        ...prev,
        authMethod: "publickey",
        keyPath: out.privatePath,
        keyFileName: out.privatePath.split(/[\\/]/).pop() ?? "",
        password: "",
      }));
      setResult(
        [
          `已生成 ${out.algorithm} ${out.bits} 位密钥`
            + (passphrase ? "（已用口令加密，口令存入系统凭据库）" : "（未设置口令）"),
          `指纹：${out.fingerprint}`,
          `私钥：${out.privatePath}`,
          `公钥：${out.publicPath}`,
          out.warning,
          "把公钥内容追加到目标机的 ~/.ssh/authorized_keys 即可免密登录。",
        ]
          .filter(Boolean)
          .join("\n"),
      );
    } catch (e) {
      setErr?.(String(e));
    } finally {
      setBusy(false);
    }
  };

  const copy = async (path: string) => {
    try {
      const line = await ipc.publicKeyOf(path);
      await navigator.clipboard.writeText(line);
      setResult((r) => `${r}\n已复制公钥到剪贴板。`);
    } catch (e) {
      setErr?.(String(e));
    }
  };

  return (
    <div className="keygen">
      <button type="button" className="small" onClick={() => setOpen((v) => !v)}>
        <Icon name="key" size={12} /> {open ? "收起生成密钥" : "生成密钥对"}
      </button>
      {open && (
        <div className="keygen-box">
          <div className="form-grid">
            <label>算法</label>
            <select value={algorithm} onChange={(e) => setAlgorithm(e.target.value as KeyAlgorithm)}>
              <option value="ed25519">Ed25519（推荐）</option>
              <option value="rsa">RSA</option>
              <option value="ecdsa">ECDSA</option>
              <option value="dsa">DSA（已淘汰）</option>
            </select>
            {(algorithm === "rsa" || algorithm === "ecdsa") && (
              <>
                <label>长度</label>
                <select value={bits} onChange={(e) => setBits(Number(e.target.value))}>
                  {algorithm === "rsa"
                    ? [2048, 3072, 4096, 8192].map((b) => (
                        <option key={b} value={b}>{b} 位</option>
                      ))
                    : [256, 384, 521].map((b) => (
                        <option key={b} value={b}>{b} 位</option>
                      ))}
                </select>
              </>
            )}
            <label>私钥格式</label>
            <select value={format} onChange={(e) => setFormat(e.target.value as KeyFormat)}>
              <option value="openssh">OpenSSH（推荐）</option>
              <option value="pem">PEM / PKCS#8</option>
              <option value="legacypem">PEM 传统（PKCS#1 / SEC1）</option>
            </select>
            <label>文件名</label>
            <input value={name} onChange={(e) => setName(e.target.value)} spellCheck={false} />
            <label>私钥口令</label>
            <input
              type="password"
              value={passphrase}
              onChange={(e) => setPassphrase(e.target.value)}
              placeholder="可选；设置后会存入系统凭据库"
            />
          </div>
          <div className="keygen-actions">
            <button type="button" className="primary small" disabled={busy} onClick={generate}>
              {busy ? "生成中…" : "生成"}
            </button>
          </div>
          {result && <pre className="keygen-result">{result}</pre>}
          {result && (
            <button type="button" className="small" onClick={() => copy(format)}>
              <Icon name="copy" size={12} /> 复制公钥
            </button>
          )}
        </div>
      )}
    </div>
  );
}

/** The shared form grid (name/host/port/user/auth + key upload row). */
export function HostFormFields({
  form,
  setForm,
  keyBusy,
  onKeyFile,
  setErr,
}: {
  form: HostFormValues;
  setForm: React.Dispatch<React.SetStateAction<HostFormValues>>;
  keyBusy: boolean;
  onKeyFile: (e: React.ChangeEvent<HTMLInputElement>) => void;
  /** Surfaces key-generation errors next to the form. */
  setErr?: (msg: string) => void;
}) {
  const ssh = form.transport === "ssh";
  return (
    <div className="host-form">
      <div className="form-grid">
      <label>协议</label>
      <select
        value={form.transport}
        onChange={(e) => {
          const transport = e.target.value as Transport;
          // Port follows the protocol unless the user already typed a
          // non-default one — switching protocol must not silently keep 22.
          setForm((prev) => ({
            ...prev,
            transport,
            port:
              prev.port === defaultPort(prev.transport) ? defaultPort(transport) : prev.port,
          }));
        }}
      >
        {(Object.keys(TRANSPORT_LABEL) as Transport[]).map((t) => (
          <option key={t} value={t}>
            {TRANSPORT_LABEL[t]}
          </option>
        ))}
      </select>
      <label>名称</label>
      <input value={form.name} onChange={(e) => setForm({ ...form, name: e.target.value })} placeholder="可选，默认用主机名" spellCheck={false} />
      <label>主机</label>
      <input value={form.host} onChange={(e) => setForm({ ...form, host: e.target.value })} placeholder="192.168.1.10" spellCheck={false} />
      <label>端口</label>
      <input
        value={form.port}
        onChange={(e) => setForm({ ...form, port: Number(e.target.value) || defaultPort(form.transport) })}
      />
      <label>分组</label>
      <input value={form.group} onChange={(e) => setForm({ ...form, group: e.target.value })} placeholder="可选，如：生产环境" spellCheck={false} />
      {ssh ? (
        <>
          <label>用户名</label>
          <input value={form.username} onChange={(e) => setForm({ ...form, username: e.target.value })} spellCheck={false} />
          <label>认证方式</label>
          <select
            value={form.authMethod}
            onChange={(e) => setForm({ ...form, authMethod: e.target.value as "password" | "publickey" })}
          >
            <option value="password">密码</option>
            <option value="publickey">私钥</option>
          </select>
          {form.authMethod === "password" ? (
            <>
              <label>密码</label>
              <input
                type="password"
                value={form.password}
                onChange={(e) => setForm({ ...form, password: e.target.value })}
                placeholder="输入覆盖旧密码，留空保持不变（存入系统凭据库）"
              />
            </>
          ) : (
            <>
              <label>私钥文件</label>
              <div className="key-upload">
                <label className={`upload-btn ${keyBusy ? "busy" : ""}`}>
                  <Icon name="file" size={13} /> {keyBusy ? "上传中…" : "选择文件上传"}
                  <input
                    type="file"
                    style={{ display: "none" }}
                    onChange={onKeyFile}
                    accept=".pem,.key,.ppk,id_rsa,id_ed25519,id_ecdsa"
                  />
                </label>
                <span className="key-file-name" title={form.keyPath}>
                  {form.keyFileName || "未选择（也可手动填路径）"}
                </span>
              </div>
              <label>私钥路径</label>
              <input
                value={form.keyPath}
                onChange={(e) => setForm({ ...form, keyPath: e.target.value })}
                placeholder={"C:\\Users\\you\\.ssh\\id_ed25519"}
                spellCheck={false}
              />
              <label>私钥口令</label>
              <input
                type="password"
                value={form.password}
                onChange={(e) => setForm({ ...form, password: e.target.value })}
                placeholder="无则留空，存入系统凭据库"
              />
            </>
          )}
        </>
      ) : (
        <>
          <label>说明</label>
          <div className="dim-note">
            {form.transport === "telnet"
              ? "Telnet 不做任何加密：账号、口令与输入内容在网络上明文传输，仅用于受信内网或实验设备。"
              : "原始 TCP 只是一条字节通道：应用不解析任何协议，远端需要自己提供登录与交互。"}
            <br />
            串口服务器 / RFC 2217 网关请选择「原始 TCP」并填入其端口；本机串口设备（COM/ttyUSB）不在本版本支持范围内。
          </div>
        </>
      )}
      </div>
      {ssh && form.authMethod === "publickey" && (
        <KeyGenPanel setForm={setForm} setErr={setErr} />
      )}
    </div>
  );
}
