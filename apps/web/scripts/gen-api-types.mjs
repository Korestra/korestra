// SPDX-License-Identifier: Apache-2.0
// Zero-dependency OpenAPI 3.1 -> TypeScript schema generator.
// Reads src/openapi.json (produced by Rust utoipa) and emits src/api.generated.ts.
// Pass `--check` to exit non-zero if src/api.generated.ts is out of date.

import fs from 'node:fs'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const __dirname = path.dirname(fileURLToPath(import.meta.url))
const webDir = path.resolve(__dirname, '..')
const specPath = path.join(webDir, 'src', 'openapi.json')
const outPath = path.join(webDir, 'src', 'api.generated.ts')

function refName(ref) {
  const prefix = '#/components/schemas/'
  if (!ref.startsWith(prefix)) {
    throw new Error(`Unsupported $ref: ${ref}`)
  }
  return ref.slice(prefix.length)
}

function renderType(schema) {
  if (!schema || typeof schema !== 'object') return 'unknown'
  if (schema.$ref) return refName(schema.$ref)

  if (Array.isArray(schema.oneOf)) {
    return schema.oneOf.map(renderType).join(' | ')
  }
  if (Array.isArray(schema.anyOf)) {
    return schema.anyOf.map(renderType).join(' | ')
  }
  if (Array.isArray(schema.allOf)) {
    if (schema.allOf.length === 1) return renderType(schema.allOf[0])
    return schema.allOf.map(renderType).join(' & ')
  }

  if (Array.isArray(schema.enum)) {
    return schema.enum.map((v) => JSON.stringify(v)).join(' | ')
  }

  if (Array.isArray(schema.type)) {
    const parts = schema.type.map((t) =>
      t === 'null' ? 'null' : renderType({ ...schema, type: t }),
    )
    return parts.join(' | ')
  }

  switch (schema.type) {
    case 'string':
      return 'string'
    case 'integer':
    case 'number':
      return 'number'
    case 'boolean':
      return 'boolean'
    case 'null':
      return 'null'
    case 'array': {
      const inner = renderType(schema.items)
      return inner.includes(' | ') || inner.includes(' & ')
        ? `Array<${inner}>`
        : `${inner}[]`
    }
    case 'object': {
      if (schema.additionalProperties && !schema.properties) {
        const val =
          schema.additionalProperties === true
            ? 'unknown'
            : renderType(schema.additionalProperties)
        return `Record<string, ${val}>`
      }
      const props = schema.properties ?? {}
      const req = new Set(schema.required ?? [])
      const entries = Object.entries(props)
      if (entries.length === 0) return 'Record<string, unknown>'
      const lines = entries.map(([k, v]) => {
        const opt = req.has(k) ? '' : '?'
        return `${k}${opt}: ${renderType(v)}`
      })
      return `{ ${lines.join('; ')} }`
    }
    default:
      return 'unknown'
  }
}

function generate(spec) {
  const schemas = spec?.components?.schemas ?? {}
  const names = Object.keys(schemas).sort()
  const out = [
    '// SPDX-License-Identifier: Apache-2.0',
    '// GENERATED FROM src/openapi.json (Rust utoipa ApiDoc). Do not edit by hand.',
    '// Regenerate with: KORESTRA_UPDATE_OPENAPI=1 cargo test -p korestra-api --test openapi_contract_test && npm run gen:api-types',
    '',
  ]

  for (const name of names) {
    const schema = schemas[name]
    if (schema.description) {
      out.push(`/** ${schema.description.replace(/\*\//g, '* /')} */`)
    }
    if (schema.type === 'object' && schema.properties) {
      const req = new Set(schema.required ?? [])
      out.push(`export interface ${name} {`)
      for (const [prop, propSchema] of Object.entries(schema.properties)) {
        if (propSchema.description) {
          out.push(`  /** ${propSchema.description.replace(/\*\//g, '* /')} */`)
        }
        const opt = req.has(prop) ? '' : '?'
        out.push(`  ${prop}${opt}: ${renderType(propSchema)}`)
      }
      // Allow extra extension keys on ProjectAccess for shared/plugin fields.
      if (name === 'ProjectAccess') {
        out.push('  [key: string]: unknown')
      }
      out.push('}')
    } else {
      out.push(`export type ${name} = ${renderType(schema)}`)
    }
    out.push('')
  }

  return out.join('\n')
}

const spec = JSON.parse(fs.readFileSync(specPath, 'utf8'))
const generated = generate(spec)

if (process.argv.includes('--check')) {
  const current = fs.existsSync(outPath) ? fs.readFileSync(outPath, 'utf8') : ''
  if (current !== generated) {
    console.error(
      'src/api.generated.ts is out of date with src/openapi.json. Run: npm run gen:api-types',
    )
    process.exit(1)
  }
  console.log('api.generated.ts matches openapi.json')
} else {
  fs.writeFileSync(outPath, generated, 'utf8')
  console.log(`wrote ${path.relative(webDir, outPath)}`)
}
