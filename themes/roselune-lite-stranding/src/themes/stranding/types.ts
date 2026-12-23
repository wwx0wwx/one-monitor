export interface StatusServer {
  id: number
  name: string
  cc: string
  city: string
  group?: string
  loc?: [number, number]
  online: boolean
  since: number
  speed?: { up?: number; down?: number }
  bandwidth?: { used: number; limit: number; base: number }
  sys?: {
    cpu?: number
    mem?: number
    disk?: number
    uptime?: number
    cores?: number
    load?: number[]
  }
  cycle?: { up: number; down: number; base: number }
  expires?: string
  os?: string
  price?: number
  currency?: string
  billing?: string
}

export interface StatusEvent {
  t: number
  server_id: number
  kind: 'offline' | 'online'
}

export interface StatusPayload {
  title: string
  servers: StatusServer[]
  totals: { servers: number; online: number; today?: number }
  events: StatusEvent[]
  hub?: { loc: [number, number] }
}
