import fs from 'node:fs'
import { compilePlan } from './plan.mjs'

if (process.argv.length !== 3) throw new Error('Usage: node experiments/guarded-continuation/compile.mjs PLAN.json')
const input = process.argv[2]
if (fs.statSync(input).size > 65536) throw new Error('Plan file exceeds 64 KiB')
const { call } = compilePlan(JSON.parse(fs.readFileSync(input, 'utf8')))
process.stdout.write(JSON.stringify(call, null, 2) + '\n')
