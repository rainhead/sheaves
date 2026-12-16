<?php

namespace KimaiPlugin\SheavesBundle\Controller;

use App\Entity\Tag;
use App\Entity\Timesheet;
use App\Entity\User;
use App\Repository\TagRepository;
use App\Repository\TimesheetRepository;
use App\Timesheet\TimesheetService;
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
    /** Says whether the change was applied now (`yes`) or before (`no`). */
    public const APPLIED = 'X-Sheaves-Applied';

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
        /** @var User $user */
        $user = $this->getUser();
        $id = $request->request->get('id');
        if (!\is_string($id) || preg_match(CreateIdSubscriber::PATTERN, $id) !== 1) {
            return $this->problem(400, 'A change needs an id, a UUID.');
        }
        $id = strtolower($id);
        $create = $request->request->all()['create'] ?? null;
        if (!\is_array($create)) {
            return $this->problem(400, 'Unknown change: only "create" is accepted so far.');
        }

        $connection = $this->entityManager->getConnection();
        $this->entityManager->beginTransaction();
        try {
            // First, before anything is read: a read made before the lock could
            // come from before the other request committed.
            $connection->executeQuery(
                'SELECT id FROM kimai2_users WHERE id = ? FOR UPDATE',
                [$user->getId()]
            );
            $response = $this->create($request, $user, $id, $create);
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
    private function create(Request $request, User $user, string $id, array $fields): Response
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
        $running = !\array_key_exists('end', $fields) || $fields['end'] === null;
        if ($running) {
            // The timer switch, as one step with the create. Kimai would end every
            // running entry at its own clock when this create lands; instead, one
            // begun at or before this create ends where this one begins, and one
            // begun after it means this create was overtaken, so it is saved
            // ended where that one begins.
            $later = null;
            foreach ($this->timesheets->getActiveEntries($user) as $active) {
                if ($active->getBegin() > $begin) {
                    $later = $later === null ? $active->getBegin() : min($later, $active->getBegin());
                }
            }
            foreach ($this->timesheets->getActiveEntries($user) as $active) {
                if ($active->getBegin() <= $begin) {
                    $this->end($active, $begin);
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
     * Ends a running entry at `$end` without validation, as Kimai's own stop of
     * running entries does, so a hidden project or a budget can't refuse a switch.
     * What was shared on it described the timer while it ran, so it goes.
     */
    private function end(Timesheet $timesheet, \DateTimeInterface $end): void
    {
        $end = \DateTime::createFromInterface($end);
        $end->setTimezone($timesheet->getBegin()->getTimezone());
        $timesheet->setEnd($end);
        $timesheet->getMetaField(MetaFieldSubscriber::PRESENCE)?->setValue(null);
        $this->service->updateTimesheet($timesheet);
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

    private function problem(int $status, string $message): Response
    {
        return new JsonResponse(['code' => $status, 'message' => $message], $status);
    }
}
