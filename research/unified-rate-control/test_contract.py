"""Small independent arithmetic oracles for the proposed Splot design.

These examples do not implement an AV2 encoder, rate predictor or Annex E verifier.
Money is in bits. Time is in display periods at a fixed rational frame rate.
"""
from dataclasses import dataclass, field
from fractions import Fraction
from itertools import permutations
import random
import unittest


class Infeasible(ValueError):
    """The supplied constraints cannot be satisfied by this plan."""


def total(n, bps, fps_num, fps_den):
    if n < 0 or min(bps, fps_num, fps_den) <= 0:
        raise ValueError("invalid clock")
    return (2*n*bps*fps_den+fps_num)//(2*fps_num)


def allocate(bits, weights, durations, floors, caps):
    """Integer weighted filling above floors. Returns grants and unusable surplus.

    Solve continuous capped shares with rational arithmetic, remove saturated
    groups, then distribute fractional bits by largest remainder and group index.
    If no positive weight remains, split by positive duration. This intentionally
    slow offline oracle can be compared with a checked implementation.
    """
    if not len(weights)==len(durations)==len(floors)==len(caps):
        raise ValueError("shape mismatch")
    if any(w < 0 or d <= 0 or not 0 <= f <= c
           for w,d,f,c in zip(weights,durations,floors,caps)):
        raise ValueError("bad group")
    slack=bits-sum(floors)
    if slack<0:
        raise Infeasible(f"lack {-slack} bits for requested floors")
    grants=list(floors)
    live=[i for i in range(len(grants)) if grants[i]<caps[i]]
    while slack and live:
        w=weights if any(weights[i] for i in live) else durations
        den=sum(w[i] for i in live)
        part={i:Fraction(slack*w[i],den) for i in live}
        hit=[i for i in live if part[i]>=caps[i]-grants[i]]
        if hit:
            for i in hit:
                slack-=caps[i]-grants[i]
                grants[i]=caps[i]
                live.remove(i)
            continue
        for i in live:
            k=int(part[i])
            grants[i]+=k
            slack-=k
        for i in sorted(live,key=lambda i:(-(part[i]%1),i))[:slack]:
            grants[i]+=1
            slack-=1
        break
    return grants,slack


@dataclass
class Ledger:
    budget: int
    reserved: dict = field(default_factory=dict)
    committed: dict = field(default_factory=dict)
    attempts: int = 0

    @property
    def free(self):
        return self.budget-sum(self.committed.values())-sum(self.reserved.values())

    def available(self, token, future_floor=0):
        # A caller replacing an active reservation recovers only its own grant.
        return self.free+self.reserved.get(token,0)-future_floor

    def admit(self, token, grant, future_floor=0):
        if token in self.committed or grant<0 or future_floor<0:
            raise ValueError('bad admission')
        if grant>self.available(token,future_floor):
            raise Infeasible('cannot reserve')
        self.reserved[token]=grant

    def attempt(self, token, actual, *, accepted, strict=True, future_floor=0):
        if token not in self.reserved or actual<0 or future_floor<0:
            raise ValueError('unknown owner or invalid size')
        self.attempts+=1
        if not accepted:
            return
        if strict and actual>self.available(token,future_floor):
            raise Infeasible('retry before commit')
        del self.reserved[token]
        self.committed[token]=actual

    def cancel(self, token):
        del self.reserved[token]


@dataclass
class Reservoir:
    """Application buffer, with one tick per completed output temporal unit."""
    capacity: int
    credit: int
    pending: int = 0
    payload: int = 0
    padding: int = 0
    lost: int = 0
    ticks: int = 0

    def __post_init__(self):
        if not 0<=self.credit<=self.capacity:
            raise ValueError('invalid initial credit')

    def add(self,bits):
        if bits<0:
            raise ValueError('negative size')
        if self.pending+bits>self.credit:
            raise Infeasible('output exceeds prior credit')
        self.pending+=bits

    def finish(self,refill,padding=0):
        if refill<0:
            raise ValueError('negative refill')
        self.add(padding)  # Actual whole padding OBU length from the encoder.
        self.padding+=padding
        self.payload+=self.pending
        amount=self.credit-self.pending+refill
        self.lost+=max(0,amount-self.capacity)
        self.credit=min(amount,self.capacity)
        self.ticks+=1
        self.pending=0


def choose(table, preferred=0, target=None, reservoir=None):
    """Exhaustive search on a SMALL, synthetic frozen plan, finest q first.

    table maps an integer base to a list of TU costs, already including offsets.
    The preferred CRF base is a lower bound. If a target is specified choose
    nearest feasible total. Break ties in favor of fewer bits, then smaller q.
    The reservoir is (capacity, initial credit, list of refills AFTER each TU).
    """
    choices=[]
    for base,sizes in sorted(table.items()):
        if base<preferred:
            continue
        if reservoir is not None:
            size,initial,refill=reservoir
            if len(sizes)!=len(refill):
                raise ValueError('missing clocks')
            b=Reservoir(size,initial)
            try:
                for bits,tick in zip(sizes,refill):
                    b.add(bits)
                    b.finish(tick)
            except Infeasible:
                continue
        if target is None:
            return base
        choices.append((abs(sum(sizes)-target),sum(sizes),base))
    if not choices:
        raise Infeasible('no feasible base')
    return min(choices)[2]


class Contract(unittest.TestCase):
    def test_fractional_clock(self):
        for num in (30000,60000):
            t=lambda n:total(n,412000,num,1001)
            self.assertEqual(sum(t(i+1)-t(i) for i in range(num)),412000*1001)
        self.assertEqual(total(130,412000,15,1),3570667)
        self.assertEqual(total(1,1,2,1),1)

    def test_repay_once(self):
        book=Ledger(1000)
        book.admit('first',250)
        book.attempt('first',400,accepted=True)
        self.assertEqual(allocate(book.free,[1]*3,[1]*3,[0]*3,[1000]*3),([200]*3,0))

    def test_overlap_and_sibling(self):
        b=Ledger(1000000)
        for t in (1,2,3):
            b.admit(t,250000)
        b.attempt(1,630000,accepted=True,strict=False)
        self.assertEqual(b.available(2),120000)
        self.assertEqual(b.available(4),-130000)
        b.admit(2,120000)
        self.assertEqual(b.free,0)
        b.cancel(2)
        self.assertEqual(b.free,120000)

    def test_retries_and_future_floor(self):
        b=Ledger(1000)
        b.admit('key',500,350)
        b.attempt('key',850,accepted=False)
        self.assertEqual(b.free,500)
        with self.assertRaises(Infeasible):
            b.attempt('key',740,accepted=True,future_floor=350)
        self.assertEqual(b.free,500)
        b.attempt('key',640,accepted=True,future_floor=350)
        self.assertEqual(b.free,360)
        with self.assertRaises(ValueError):
            b.attempt('key',100,accepted=True)
        self.assertFalse(b.reserved)

    def test_signed_overdraw(self):
        b=Ledger(100)
        b.admit(0,100)
        b.attempt(0,128,accepted=True,strict=False)
        self.assertEqual(b.free,-28)
        with self.assertRaises(Infeasible):
            allocate(b.free,[1],[1],[1],[100])

    def test_completion_order(self):
        results=set()
        for order in permutations(range(3)):
            b=Ledger(900)
            for i in range(3):
                b.admit(i,300)
            done={}
            for i in order:
                done[i]=[260,310,270][i]
            # The worker may finish in any order. Only the coding queue commits.
            for i in range(3):
                b.attempt(i,done[i],accepted=True)
            results.add((b.free,tuple(b.committed.items())))
        self.assertEqual(results,{(60,((0,260),(1,310),(2,270)))})

    def test_rounding_caps_zeroes(self):
        self.assertEqual(allocate(7,[1]*3,[1]*3,[0]*3,[7]*3),([3,2,2],0))
        self.assertEqual(allocate(8,[0,0],[1,3],[0,0],[9,9]),([2,6],0))
        self.assertEqual(allocate(8,[1,0],[1,3],[0,0],[5,9]),([5,3],0))
        self.assertEqual(allocate(8,[1,0],[1,3],[0,0],[9,9]),([8,0],0))
        self.assertEqual(allocate(8,[1,0],[1,3],[0,0],[3,4]),([3,4],1))
        self.assertEqual(allocate(4,[],[],[],[]),([],4))

    def test_random_allocation(self):
        gen=random.Random(301)
        for _ in range(1000):
            n=gen.randrange(1,16)
            weights=[gen.randrange(8) for _ in range(n)]
            f=[gen.randrange(9) for _ in range(n)]
            c=[v+gen.randrange(40) for v in f]
            b=sum(f)+gen.randrange(500)
            a,left=allocate(b,weights,[1]*n,f,c)
            self.assertEqual(sum(a)+left,b)
            self.assertEqual(left,max(0,b-sum(c)))
            self.assertTrue(all(lo<=v<=hi for lo,v,hi in zip(f,a,c)))

    def test_wide_product(self):
        n=(1<<90)+2
        a,left=allocate(n,[(1<<63)]*2,[1,1],[0,0],[n,n])
        self.assertEqual((a,left),([n//2,n//2],0))

    def test_hidden_and_repeat(self):
        r=Reservoir(1000,700)
        for bits in (200,150,300):
            r.add(bits)
        self.assertEqual((r.credit,r.ticks),(700,0))
        r.finish(100)
        self.assertEqual((r.credit,r.ticks),(150,1))
        r.add(16)
        r.finish(100)
        self.assertEqual((r.credit,r.ticks,r.payload),(234,2,666))

    def test_no_refill_before_removal(self):
        r=Reservoir(1000,400)
        r.add(350)
        with self.assertRaises(Infeasible):
            r.add(60)
        self.assertEqual((r.pending,r.payload,r.ticks),(350,0,0))

    def test_padding_is_not_useful_video(self):
        for pad in (0,80):
            r=Reservoir(1000,1000)
            r.add(24)
            r.finish(104,pad)
            self.assertEqual((r.payload-r.padding,r.credit,r.lost),(24,1000,80-pad))

    def test_modes_on_the_same_plan(self):
        grid={80:[600,200],81:[470,200],82:[400,200],83:[300,180]}
        self.assertEqual(choose(grid,preferred=81),81)
        self.assertEqual(choose(grid,preferred=81,reservoir=(999,900,[0,0])),81)
        self.assertEqual(choose(grid,preferred=81,reservoir=(999,420,[400,400])),82)
        self.assertEqual(choose(grid,target=785),80)
        # q82 needs 600 bits through the second removal. At 490 initial
        # only 590 are available, while 500 initial just fits.
        self.assertEqual(choose(grid,target=785,reservoir=(999,490,[100,100])),83)
        self.assertEqual(choose(grid,target=785,reservoir=(999,500,[100,100])),82)

    def test_short_prefix_beats_total(self):
        grid={110:[410,10],111:[380,30]}
        self.assertEqual(choose(grid,target=420,reservoir=(600,400,[100,100])),111)
        with self.assertRaises(Infeasible):
            choose(grid,target=420,reservoir=(600,300,[500,500]))

    def test_saturated_credit_does_not_bank(self):
        grid={40:[10,550],41:[10,470]}
        self.assertEqual(choose(grid,reservoir=(500,500,[200,200])),41)

    def test_nonmonotonic_cost(self):
        grid={100:[100],101:[80],102:[83],103:[65]}
        self.assertEqual(choose(grid,target=83),102)


if __name__=='__main__':
    unittest.main()

