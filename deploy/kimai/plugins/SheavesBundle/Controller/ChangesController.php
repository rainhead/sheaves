<?php

namespace KimaiPlugin\SheavesBundle\Controller;

use App\Entity\Tag;
use App\Entity\Timesheet;
use App\Entity\User;
use App\Repository\TagRepository;
use App\Repository\TimesheetRepository;
use App\Timesheet\TimesheetService;
use Doctrine\DBAL\LockMode;
use Doctrine\ORM\EntityManagerInterface;
use KimaiPlugin\SheavesBundle\EventSubscriber\CreateIdSubscriber;
use KimaiPlugin\SheavesBundle\EventSubscriber\MetaFieldSubscriber;
use Symfony\Bundle\FrameworkBundle\Controller\AbstractController;
use Symfony\Component\HttpFoundation\JsonResponse;
use Symfony\Component\HttpFoundation\Request;
use Symfony\Component\HttpFoundation\Response;
use Symfony\Component\HttpKernel\HttpKernelInterface;
use Symfony\Component\Routing\Attribute\Route;
use Symfony\Component\Security\Http\Attribute\IsGranted;

/**
 * Applies one change from Sheaves' queue at most once.
 *
 * Each change carries an id. A change that was applied before is not applied
 * again: the reply then says so, with the entry as it is now. That is what lets a
 * queue whose reply was lost send the change again without guessing whether the
 * first attempt landed. See docs/kimai-port.md, phase 4b.
 *
 * The change itself is handed to Kimai's own API controller, as a request made
 * inside this one, so it is parsed, validated, checked for permission and
 * answered exactly as Kimai's API would. All of it runs in one database
 * transaction, after locking the user's row: two changes for one user, whether
 * from two machines or a retry that overtakes its first attempt, run one after
 * the other. The change ids are kept in custom fields, whose values have no
 * unique index, so the lock is what makes a change apply once.
 */
#[IsGranted('API')]
final class ChangesController extends AbstractController
{
    /**
     * Says whether the change was applied now (`yes`), before (`no`), or, for a
     * stop, not at all because the entry's end changed since it was read
     * (`conflict`).
     */
    public const APPLIED = 'X-Sheaves-Applied';

    /**
     * On every answer this endpoint gives, refusals included. An answer without
     * it came from something else, such as Kimai's router when the plugin isn't
     * loaded, and says nothing about the change: Sheaves keeps the change.
     */
    public const ENDPOINT = 'X-Sheaves-Endpoint';

    /** How many change ids an entry keeps. The queue sends one change at a time. */
    private const KEPT_CHANGES = 100;

    /** The tag Sheaves puts on time logged without a timer. */
    private const LOGGED_TAG = 'logged';

    public function __construct(
        private readonly EntityManagerInterface $entityManager,
        private readonly HttpKernelInterface $kernel,
        private readonly TimesheetRepository $timesheets,
        private readonly TagRepository $tags,
        private readonly TimesheetService $service,
    ) {
    }

    #[Route(methods: ['POST'], path: '/sheaves/changes', name: 'sheaves_post_change')]
    public function postAction(Request $request): Response
    {
        $response = $this->handle($request);
        $response->headers->set(self::ENDPOINT, '1');

        return $response;
    }

    private function handle(Request $request): Response
    {
        /** @var User $user */
        $user = $this->getUser();
        $id = $request->request->get('id');
        if (!\is_string($id) || preg_match(CreateIdSubscriber::PATTERN, $id) !== 1) {
            return $this->problem(400, 'A change needs an id, a UUID.');
        }
        $id = strtolower($id);
        $machine = $request->request->get('machine');
        if (!\is_string($machine) || preg_match('/^[0-9a-z]{0,16}$/', $machine) !== 1) {
            return $this->problem(400, 'A change needs the id of the machine that sent it.');
        }
        $body = $request->request->all();
        $kinds = array_values(array_intersect(['create', 'update', 'stop', 'delete'], array_keys($body)));
        if (\count($kinds) !== 1 || !\is_array($body[$kinds[0]])) {
            return $this->problem(400, 'A change is exactly one of create, update, stop or delete.');
        }
        [$kind, $fields] = [$kinds[0], $body[$kinds[0]]];
        $request->attributes->set(CreateIdSubscriber::MACHINE, $machine);

        $connection = $this->entityManager->getConnection();
        $this->entityManager->beginTransaction();
        try {
            // First, before anything is read: a read made before the lock could
            // come from before the other request committed.
            $connection->executeQuery(
                'SELECT id FROM kimai2_users WHERE id = ? FOR UPDATE',
                [$user->getId()]
            );
            $response = match ($kind) {
                'create' => $this->create($request, $user, $id, $machine, $fields),
                'delete' => $this->delete($request, $user, $fields),
                default => $this->change($request, $user, $id, $machine, $kind, $fields),
            };
            if ($response->isSuccessful()) {
                $this->entityManager->flush();
                $this->entityManager->commit();
            } else {
                $this->entityManager->rollback();
            }

            return $response;
        } catch (\Throwable $error) {
            $this->entityManager->rollback();
            throw $error;
        }
    }

    /** @param array<string, mixed> $fields */
    private function create(Request $request, User $user, string $id, string $machine, array $fields): Response
    {
        $existing = $this->entityManager->getConnection()->fetchOne(
            'SELECT t.id FROM kimai2_timesheet t
               JOIN kimai2_timesheet_meta m ON m.timesheet_id = t.id
              WHERE t.user = ? AND m.name = ? AND m.value = ?
              ORDER BY t.id LIMIT 1',
            [$user->getId(), MetaFieldSubscriber::CREATE_ID, $id]
        );
        if ($existing !== false) {
            return $this->passOn($request, 'GET', '/api/timesheets/' . $existing, null, 'no');
        }

        $begin = $this->instant($fields['begin'] ?? null, $user);
        if ($begin === null) {
            return $this->problem(400, 'A create needs a begin.');
        }
        // Kimai's request decoder hands a JSON null on as empty text.
        $running = !\array_key_exists('end', $fields) || $fields['end'] === null || $fields['end'] === '';
        if ($running) {
            unset($fields['end']);
        }
        if ($running) {
            // The timer switch, as one step with the create. Kimai would end every
            // running entry at its own clock when this create lands; instead, one
            // begun at or before this create ends where this one begins, and one
            // begun after it means this create was overtaken, so it is saved
            // ended where that one begins.
            $actives = $this->lockedActiveEntries($user);
            $later = null;
            foreach ($actives as $active) {
                if ($active->getBegin() > $begin) {
                    $later = $later === null ? $active->getBegin() : min($later, $active->getBegin());
                }
            }
            foreach ($actives as $active) {
                if ($active->getBegin() <= $begin) {
                    $this->end($active, $begin, $machine);
                }
            }
            if ($later !== null) {
                $fields['end'] = $later->format(\DateTimeInterface::ATOM);
            }
        }
        if ($this->wantsLoggedTag($fields)) {
            $this->ensureLoggedTag();
        }

        $request->attributes->set(CreateIdSubscriber::ATTRIBUTE, $id);

        return $this->passOn($request, 'POST', '/api/timesheets', $fields, 'yes');
    }

    /**
     * An update or a stop of one of the user's entries. Both record their id on
     * the entry, and an end they set; a stop applies only while the entry's end is
     * still the one the queue read (`endWas`), since it was decided from that.
     *
     * @param array<string, mixed> $fields
     */
    private function change(Request $request, User $user, string $id, string $machine, string $kind, array $fields): Response
    {
        $timesheet = $this->ownTimesheet($user, $fields['timesheet'] ?? null);
        if ($timesheet === null) {
            return $this->problem(404, 'Not found');
        }
        $path = '/api/timesheets/' . $timesheet->getId();
        $applied = json_decode($timesheet->getMetaField(MetaFieldSubscriber::CHANGES)?->getValue() ?? '[]', true);
        $applied = \is_array($applied) ? $applied : [];
        if (\in_array($id, $applied, true)) {
            return $this->passOn($request, 'GET', $path, null, 'no');
        }
        unset($fields['timesheet']);
        if ($kind === 'stop') {
            if (!\array_key_exists('endWas', $fields) || !\array_key_exists('end', $fields)) {
                return $this->problem(400, 'A stop needs an end and the end it read.');
            }
            // Kimai's request decoder hands a JSON null on as empty text.
            $wasRunning = $fields['endWas'] === null || $fields['endWas'] === '';
            $was = $wasRunning ? null : $this->instant($fields['endWas'], $user);
            if (!$wasRunning && $was === null) {
                return $this->problem(400, 'The end a stop read is not a time.');
            }
            $current = $timesheet->getEnd();
            $same = $current === null || $was === null
                ? $current === null && $was === null
                : $current->getTimestamp() === $was->getTimestamp();
            if (!$same) {
                return $this->passOn($request, 'GET', $path, null, 'conflict');
            }
            $fields = ['end' => $fields['end']];
        }
        if (\array_key_exists('end', $fields)) {
            // An end is set, never taken away: Sheaves doesn't reopen an entry.
            $end = $this->instant($fields['end'], $user);
            if ($end === null) {
                return $this->problem(400, 'The end is not a time.');
            }
            CreateIdSubscriber::setField(
                $timesheet,
                MetaFieldSubscriber::END,
                CreateIdSubscriber::endRecord($machine, $end)
            );
            CreateIdSubscriber::setField($timesheet, MetaFieldSubscriber::PRESENCE, null);
        }
        $applied[] = $id;
        CreateIdSubscriber::setField(
            $timesheet,
            MetaFieldSubscriber::CHANGES,
            json_encode(\array_slice($applied, -self::KEPT_CHANGES), \JSON_THROW_ON_ERROR)
        );

        // Kimai's own PATCH checks the right to edit (an invoiced entry is
        // refused) and validates; refused, the transaction is rolled back with it.
        return $this->passOn($request, 'PATCH', $path, $fields, 'yes');
    }

    /**
     * A delete. An entry that is gone counts as deleted before: whoever deleted
     * it, the user's change has nothing left to do.
     *
     * @param array<string, mixed> $fields
     */
    private function delete(Request $request, User $user, array $fields): Response
    {
        $timesheet = $this->ownTimesheet($user, $fields['timesheet'] ?? null);
        if ($timesheet === null) {
            $id = self::entryId($fields['timesheet'] ?? null);
            if ($id === null || $this->timesheets->find($id) !== null) {
                return $this->problem(404, 'Not found');
            }

            return new Response('', 204, [self::APPLIED => 'no']);
        }

        return $this->passOn($request, 'DELETE', '/api/timesheets/' . $timesheet->getId(), null, 'yes');
    }

    /**
     * One of the user's own entries, loaded after the lock. Kimai's request
     * decoder hands numbers on as text, ready for its forms.
     */
    private function ownTimesheet(User $user, mixed $id): ?Timesheet
    {
        $id = self::entryId($id);
        if ($id === null) {
            return null;
        }
        // Locked as it is read: Kimai's own writes, such as a stop pressed in its
        // web pages, don't take the user's lock, but they do wait for the row's,
        // and a locking read sees the latest committed end rather than the
        // transaction's snapshot.
        $timesheet = $this->entityManager->find(Timesheet::class, $id, LockMode::PESSIMISTIC_WRITE);

        return $timesheet !== null && $timesheet->getUser()?->getId() === $user->getId() ? $timesheet : null;
    }

    /**
     * The user's running entries, locked as they are read, for the same reason as
     * in ownTimesheet.
     *
     * @return list<Timesheet>
     */
    private function lockedActiveEntries(User $user): array
    {
        return $this->entityManager
            ->createQuery('SELECT t FROM ' . Timesheet::class . ' t WHERE t.user = :user AND t.end IS NULL')
            ->setParameter('user', $user)
            ->setLockMode(LockMode::PESSIMISTIC_WRITE)
            ->getResult();
    }

    /**
     * Ends a running entry at `$end` without validation, as Kimai's own stop of
     * running entries does, so a hidden project or a budget can't refuse a switch.
     * What was shared on it described the timer while it ran, so it goes.
     */
    private function end(Timesheet $timesheet, \DateTimeInterface $end, string $machine): void
    {
        $end = \DateTime::createFromInterface($end);
        $end->setTimezone($timesheet->getBegin()->getTimezone());
        $timesheet->setEnd($end);
        CreateIdSubscriber::setField($timesheet, MetaFieldSubscriber::PRESENCE, null);
        CreateIdSubscriber::setField($timesheet, MetaFieldSubscriber::END, CreateIdSubscriber::endRecord($machine, $end));
        // Saves without validation, as Kimai's own stop of running entries does.
        $this->service->saveTimesheet($timesheet);
    }

    /** @param array<string, mixed> $fields */
    private function wantsLoggedTag(array $fields): bool
    {
        $tags = $fields['tags'] ?? '';
        $names = \is_array($tags) ? $tags : explode(',', (string) $tags);

        return \in_array(self::LOGGED_TAG, array_map('trim', $names), true);
    }

    private function ensureLoggedTag(): void
    {
        if ($this->tags->findTagByName(self::LOGGED_TAG) === null) {
            $this->tags->saveTag((new Tag())->setName(self::LOGGED_TAG));
        }
    }

    /** A time as Kimai's API reads one: with an offset, or in the user's zone. */
    private function instant(mixed $text, User $user): ?\DateTimeImmutable
    {
        if (!\is_string($text) || $text === '') {
            return null;
        }
        try {
            return new \DateTimeImmutable($text, new \DateTimeZone($user->getTimezone()));
        } catch (\Exception) {
            return null;
        }
    }

    /**
     * Hands a request to Kimai's own API, inside this one and its transaction, and
     * marks its answer with whether this change was applied now.
     *
     * @param array<string, mixed>|null $body
     */
    private function passOn(Request $request, string $method, string $path, ?array $body, string $applied): Response
    {
        $inner = Request::create(
            $path,
            $method,
            [],
            $request->cookies->all(),
            [],
            $request->server->all(),
            $body === null ? null : json_encode($body, \JSON_THROW_ON_ERROR)
        );
        $inner->headers->set('Content-Type', 'application/json');
        $inner->headers->set('Accept', 'application/json');
        $response = $this->kernel->handle($inner, HttpKernelInterface::SUB_REQUEST);
        if ($response->isSuccessful()) {
            $response->headers->set(self::APPLIED, $applied);
        }

        return $response;
    }

    private static function entryId(mixed $id): ?int
    {
        $id = filter_var($id, \FILTER_VALIDATE_INT, ['options' => ['min_range' => 1]]);

        return $id === false ? null : $id;
    }

    private function problem(int $status, string $message): Response
    {
        return new JsonResponse(['code' => $status, 'message' => $message], $status);
    }
}
