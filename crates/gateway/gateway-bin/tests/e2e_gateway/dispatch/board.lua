-- Single isolated endpoint; the IDs intentionally do not encode priority.
-- Ordered by descending priority 9,7,4,1. Restricted requests need 29 or 14.
local owners, inbox, log = KEYS[1], KEYS[2], KEYS[3]
local normal, special, tickets = KEYS[4], KEYS[5], KEYS[6]
local action, op, request, restricted, body = unpack(ARGV)
local queue = restricted == '1' and special or normal
local current = redis.call('HGET', inbox, op)
local function record(kind, slot, payload)
  redis.call('XADD', log, '*', 'op', op, 'rid', request, 'phase', kind,
             'slot', slot, 'body', payload)
end
local function result(code, free)
  return {code, redis.call('XLEN', log), free or 0}
end

if action == 'return' or action == 'reject' then
  if current == 'done' then return result(-1) end
  if current ~= 'released:' .. body then return result(-2) end
  record(action == 'return' and 'returned' or 'rejected', body, '')
  redis.call('HSET', inbox, op, 'done')
  return result(1)
end
if action == 'release' then
  if current == 'done' or current == 'released:' .. body then return result(-1) end
  if current ~= body or redis.call('HGET', owners, body) ~= op then return result(-2) end
  record('released', body, '')
  redis.call('HDEL', owners, body)
  redis.call('HSET', inbox, op, 'released:' .. body)
  return result(1)
end

-- No automatic re-dispatch of an ambiguous attempt, even if the reply was lost.
if current and current ~= 'waiting' then return result(-1) end
if not current then
  if redis.call('XLEN', log) >= 4096 or
     redis.call('ZCARD', normal) + redis.call('ZCARD', special) >= 64 then return result(-3) end
  if action == 'redis' then record('accepted', 0, body) end
  redis.call('HSET', inbox, op, 'waiting')
  redis.call('ZADD', queue, redis.call('INCR', tickets), op)
end
-- An older waiter can only block a slot it can actually use. Keep polling
-- read-only until this request reaches the front of its compatibility class.
if redis.call('ZRANGE', queue, 0, 0)[1] ~= op then return result(0) end
local other = queue == special and normal or special
local head = redis.call('ZRANGE', other, 0, 0, 'WITHSCORES')
local older = head[2] and tonumber(head[2]) < tonumber(redis.call('ZSCORE', queue, op))
local free, selected = 0, 0
for i, slot in ipairs({83,29,66,14}) do
  local reserved = older and (other == normal or slot == 29 or slot == 14)
  if not reserved and not redis.call('HGET', owners, slot) then
    free = free + 2^(i-1)
    if selected == 0 and (restricted == '0' or slot == 29 or slot == 14) then
      selected = slot
    end
  end
end
if selected ~= 0 then
  record('matched', selected, '')
  redis.call('ZREM', queue, op)
  redis.call('HSET', owners, selected, op)
  redis.call('HSET', inbox, op, selected)
end
return result(selected, free)
