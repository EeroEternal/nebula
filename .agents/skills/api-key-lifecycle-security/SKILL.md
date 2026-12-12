---
name: api-key-lifecycle-security
description: "Financial-grade API key lifecycle security standards: irreversible hash storage, single-reveal upon create/rotate in modal dialogs with copy/download, and masked read-only display. Use when designing, reviewing, or implementing API key management, rotation, creation, display, or storage."
---

# API Key 生命周期与金融合规安全规范 (API Key Lifecycle Security)

## 核心原则 (Core Tenets)

在银行、金融机构以及高等级数据合规要求（如 PCI-DSS / 等保三级）下，API 密钥具有凭证（Credential）等同效力。必须遵循以下黄金原则：

1. **不可逆存储 (Irreversible Hash Storage)**：
   - 数据库**严禁**明文存储 API 密钥。
   - 数据库仅保存密钥的单向加盐哈希（如 SHA-256 / PBKDF2 / Argon2）。
   - 任何内部人员、只读数据库备份、SQL 注入攻击均无法还原任何现存的有效通信密钥。

2. **单次展示 (Single Reveal Principle)**：
   - 完整明文密钥**仅且仅在**创建（Create）或重置（Rotate）成功的瞬间返回给调用方（CLI/API）一次。
   - 响应必须明确提示合规警示：“出于安全合规要求，此密钥仅展示一次，之后将无法再次查看完整明文。如遗失可随时通过重置获取新密钥。”

3. **历史只读脱敏 (Strict Masking for Saved Keys)**：
   - 列表（List）与详情（Detail）接口中，密钥字段必须脱敏（如 `sk-link-abc1••••••••ef89`）。
   - 禁止返回或复原完整明文；若调用方需要新密钥，应引导其执行「重置密钥」。

4. **遗失即重置 (Rotation Over Recovery)**：
   - 行业标准（AWS KMS, OpenAI, Anthropic, Stripe）不提供“反查已创建明文”的功能。
   - 密钥遗失的唯一合规补救机制是 **「重置密钥 (Rotate Key)」**：
     - 重置时使旧密钥立即作废（或在双密钥轮转宽限期内平滑过渡）；
     - 生成新密钥并单次返回。

---

## 检查清单 (PR / Review Checklist)

- [ ] 存储层没有新增任何保存明文 API Key 的字段。
- [ ] 密钥仅在 `create` 或 `rotate` API/CLI 响应中返回 1 次，列表和查询接口均返回脱敏值。
